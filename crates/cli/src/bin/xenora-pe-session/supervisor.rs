// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{self, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use xenora::guest_file_export::{GuestExport, SupervisorExport};

use super::Options;
use super::host_output::{self, HostOutput, Report};
use super::input;
use super::wire::{self, MAX_FRAMES, Reply, Request};

const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(super) enum Failure {
    Deadline(&'static str),
    Session(String),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Session(error.to_string())
    }
}

struct WorkerProcess {
    child: Child,
    requests: ChildStdin,
    export: Option<SupervisorExport>,
    replies: Receiver<io::Result<Option<Reply>>>,
}

enum HostRequests {
    Interactive(Receiver<io::Result<Request>>),
    Replay(std::vec::IntoIter<u32>),
}

impl WorkerProcess {
    fn start(options: &Options) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--experimental", "--worker", "--pe"])
            .arg(&options.executable.path)
            .args(["--graphics-backend", options.backend.name(), "--max-steps"])
            .arg(options.steps.to_string())
            .args(["--gdk-runtime", options.gdk_runtime.name()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(digest) = options.executable.digest_hex() {
            command.arg("--sha256").arg(digest);
        }
        for companion in &options.companions {
            command.arg("--package").arg(&companion.path);
            if let Some(digest) = companion.digest_hex() {
                command.arg(digest);
            }
        }
        if options.deterministic_clock {
            command.arg("--deterministic-clock");
        }
        if options.frame_profile {
            command.arg("--frame-profile");
        }
        options.environment.forward(&mut command);
        if let Some(path) = &options.standard_input {
            command.arg("--stdin-file").arg(path);
        }
        let export = if let Some(GuestExport::Host {
            guest_path,
            destination,
        }) = &options.export
        {
            let (export, fd) = SupervisorExport::attach(&mut command, destination)?;
            command
                .arg("--guest-file-export-worker")
                .arg(guest_path)
                .arg(fd.to_string());
            Some(export)
        } else {
            None
        };
        if !options.arguments.is_empty() {
            command.arg("--").args(&options.arguments);
        }
        let child = command.spawn();
        drop(command);
        let mut child = child?;
        let requests = child.stdin.take().expect("worker stdin was piped");
        let stdout = child.stdout.take().expect("worker stdout was piped");
        let (send, replies) = sync_channel(1);
        let worker = Self {
            child,
            requests,
            export,
            replies,
        };
        std::thread::Builder::new().spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                let reply = wire::read_reply(&mut stdout);
                let more = matches!(reply, Ok(Some(_)));
                if send.send(reply).is_err() || !more {
                    break;
                }
            }
        })?;
        Ok(worker)
    }

    fn receive(&self, deadline: Instant, phase: &'static str) -> Result<Option<Reply>, Failure> {
        loop {
            // The host can stop reading while the guest is still executing.
            // Keep the phase deadline while polling for that disconnection.
            host_output::check_connection()?;
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Failure::Deadline(phase))?;
            match self.replies.recv_timeout(remaining.min(POLL_INTERVAL)) {
                Ok(reply) => return Ok(reply?),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Session("worker reply channel closed".into()));
                }
            }
        }
    }

    fn wait_for_input(&mut self, requests: &mut HostRequests) -> Result<Request, Failure> {
        loop {
            host_output::check_connection()?;
            if let Some(status) = self.child.try_wait()? {
                return Err(Failure::Session(format!(
                    "worker exited while waiting for input ({status})"
                )));
            }
            if !matches!(self.replies.try_recv(), Err(TryRecvError::Empty)) {
                return Err(Failure::Session(
                    "worker left its input boundary before a request".into(),
                ));
            }
            match requests {
                HostRequests::Replay(inputs) => {
                    return Ok(inputs.next().map_or(Request::Stop, Request::Input));
                }
                HostRequests::Interactive(inputs) => match inputs.recv_timeout(POLL_INTERVAL) {
                    Ok(request) => return Ok(request?),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(Failure::Session("host input channel closed".into()));
                    }
                },
            }
        }
    }

    fn finish(&mut self, deadline: Instant) -> Result<(), Failure> {
        if !matches!(self.receive(deadline, "shutdown")?, Some(Reply::Done)) {
            return Err(Failure::Session("worker did not finish the session".into()));
        }
        if self.receive(deadline, "shutdown")?.is_some() {
            return Err(Failure::Session("worker replied after Done".into()));
        }
        loop {
            host_output::check_connection()?;
            if let Some(status) = self.child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(Failure::Session(format!("worker exited with {status}")))
                };
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Failure::Deadline("shutdown"))?;
            std::thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn read_stdin() -> io::Result<Receiver<io::Result<Request>>> {
    let (send, inputs) = sync_channel(1);
    std::thread::Builder::new().spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let request = input::read_request(&mut input);
            let more = matches!(request, Ok(Request::Input(_)));
            if send.send(request).is_err() || !more {
                break;
            }
        }
    })?;
    Ok(inputs)
}

pub(super) fn run(options: &Options) -> Result<(), Failure> {
    let replay = options
        .replay
        .as_deref()
        .map(input::read_replay)
        .transpose()
        .map_err(Failure::Session)?;
    let deadline = Instant::now() + options.phase_limit;
    let started = Instant::now();
    let mut worker = WorkerProcess::start(options)?;
    if !matches!(worker.receive(deadline, "startup")?, Some(Reply::Ready)) {
        return Err(Failure::Session(
            "worker did not reach the initial input boundary".into(),
        ));
    }

    let mut requests = match replay {
        Some(inputs) => HostRequests::Replay(inputs.into_iter()),
        None => HostRequests::Interactive(read_stdin()?),
    };
    let output = HostOutput::start(options.present)?;
    output.publish(Report::Ready, deadline, "startup")?;
    let mut frames = 0;
    loop {
        let request = worker.wait_for_input(&mut requests)?;
        let deadline = Instant::now() + options.phase_limit;
        if matches!(request, Request::Stop) {
            wire::write_request(&mut worker.requests, request)?;
            worker.finish(deadline)?;
            if let Some(export) = worker.export.take() {
                host_output::check_connection()?;
                if Instant::now() >= deadline {
                    return Err(Failure::Deadline("shutdown"));
                }
                export.publish()?;
            }
            output.publish(Report::Done(frames), deadline, "shutdown")?;
            return Ok(());
        }
        if frames == MAX_FRAMES {
            return Err(Failure::Session(format!(
                "session accepts at most {MAX_FRAMES} inputs"
            )));
        }
        wire::write_request(&mut worker.requests, request)?;
        let received = worker.receive(deadline, "frame")?;
        // Supervisor monotonic time at the moment the worker's frame arrived.
        let presented_ns = started.elapsed().as_nanos() as u64;
        let Some(Reply::Frame {
            width,
            height,
            rgba,
        }) = received
        else {
            return Err(Failure::Session("worker did not deliver a frame".into()));
        };
        if !matches!(worker.receive(deadline, "frame")?, Some(Reply::Ready)) {
            return Err(Failure::Session(
                "worker did not return to its input boundary after a frame".into(),
            ));
        }
        frames += 1;
        output.publish(
            Report::Frame {
                sequence: frames,
                width,
                height,
                presented_ns,
                rgba,
                pixels: options.pixels,
            },
            deadline,
            "frame",
        )?;
    }
}
