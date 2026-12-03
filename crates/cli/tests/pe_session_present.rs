// SPDX-License-Identifier: GPL-3.0-or-later

//! The `--present` supervisor streams the frames a real authored guest renders
//! to a live host over a bounded binary channel.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const EXECUTABLE: &str = env!("CARGO_BIN_EXE_xenora-pe-session");
const TIMEOUT: Duration = Duration::from_secs(20);
const MAGIC: [u8; 4] = *b"XPF1";
const FRAME_HEADER: usize = 8 + 4 + 4 + 8 + 32;
const MAX_DIMENSION: u32 = 256;

#[derive(Debug, PartialEq, Eq)]
enum Message {
    Ready,
    Frame {
        sequence: u64,
        width: u32,
        height: u32,
        presented_ns: u64,
        sha256: [u8; 32],
        rgba: Vec<u8>,
    },
    Done {
        frames: u64,
    },
}

fn fixture_directory() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("authored-session-present-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session/build-authored-session.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&directory)
            .output()
            .expect("build authored session fixtures");
        assert!(build.status.success(), "{build:?}");
        directory
    })
}

fn fixture(name: &str) -> PathBuf {
    fixture_directory().join(format!("{name}.exe"))
}

fn sha256(path: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
}

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: ChildStdout,
}

impl Session {
    fn start(name: &str) -> Self {
        Self::start_with_args(name, &[])
    }

    fn start_with_args(name: &str, extra: &[&str]) -> Self {
        let guest = fixture(name);
        let pin = sha256(&guest);
        let mut child = Command::new(EXECUTABLE)
            .arg("--experimental")
            .arg("--pe")
            .arg(&guest)
            .args(["--sha256", &pin, "--present"])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start xenora-pe-session");
        let output = child.stdout.take().expect("piped stdout");
        Self {
            input: Some(child.stdin.take().expect("piped stdin")),
            output,
            child,
        }
    }

    fn read_exact(&mut self, buffer: &mut [u8]) {
        self.output
            .read_exact(buffer)
            .unwrap_or_else(|error| panic!("read presentation stream: {error}"));
    }

    fn read_magic(&mut self) {
        let mut magic = [0; 4];
        self.read_exact(&mut magic);
        assert_eq!(magic, MAGIC);
    }

    fn read_message(&mut self) -> Message {
        let mut head = [0; 5];
        self.read_exact(&mut head);
        let length = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        assert!(
            length <= FRAME_HEADER + (MAX_DIMENSION as usize) * (MAX_DIMENSION as usize) * 4,
            "message exceeds the bounded size: {length}"
        );
        let mut payload = vec![0; length];
        self.read_exact(&mut payload);
        match head[0] {
            b'R' => {
                assert!(payload.is_empty());
                Message::Ready
            }
            b'D' => {
                assert_eq!(payload.len(), 8);
                Message::Done {
                    frames: u64::from_le_bytes(payload[..8].try_into().unwrap()),
                }
            }
            b'F' => {
                assert!(payload.len() >= FRAME_HEADER);
                let sequence = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                let width = u32::from_le_bytes(payload[8..12].try_into().unwrap());
                let height = u32::from_le_bytes(payload[12..16].try_into().unwrap());
                let presented_ns = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                let mut sha256 = [0; 32];
                sha256.copy_from_slice(&payload[24..FRAME_HEADER]);
                let rgba = payload[FRAME_HEADER..].to_vec();
                assert_eq!(rgba.len(), (width * height * 4) as usize);
                Message::Frame {
                    sequence,
                    width,
                    height,
                    presented_ns,
                    sha256,
                    rgba,
                }
            }
            other => panic!("unknown presentation tag {other:?}"),
        }
    }

    fn send(&mut self, input: u32) {
        writeln!(
            self.input.as_mut().expect("session input is open"),
            "{input}"
        )
        .expect("send a live input");
    }

    /// Closing stdin requests a guest Stop.
    fn close_input(&mut self) {
        self.input = None;
    }

    fn finish(mut self) -> ExitStatus {
        self.input = None;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for session") {
                return status;
            }
            assert!(Instant::now() < deadline, "session did not exit after EOF");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn gdk_lifecycle_guest_presents_an_exact_native_metal_frame() {
    let mut session = Session::start_with_args(
        "authored-session-gdk",
        &[
            "--gdk-runtime",
            "synthetic",
            "--graphics-backend",
            "metal",
            "--deterministic-clock",
        ],
    );
    session.read_magic();
    assert_eq!(session.read_message(), Message::Ready);
    session.send(0);
    let (sequence, width, height, _, digest, rgba) = frame(session.read_message());
    assert_eq!((sequence, width, height), (1, 4, 3));
    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&rgba)));
    let pixels: Vec<u32> = rgba
        .chunks_exact(4)
        .map(|pixel| u32::from_le_bytes(pixel.try_into().unwrap()))
        .collect();
    assert_eq!(pixels.len(), 12);
    for (index, &pixel) in pixels.iter().enumerate() {
        assert_eq!(
            pixel,
            if index % 4 == 0 {
                0xff0000ff
            } else {
                0xff3c0100
            }
        );
    }
    session.close_input();
    assert_eq!(session.read_message(), Message::Done { frames: 1 });
    assert!(session.finish().success());
}

#[test]
fn gdk_guest_requires_explicit_runtime_selection() {
    let output = Command::new(EXECUTABLE)
        .arg("--experimental")
        .arg("--pe")
        .arg(fixture("authored-session-gdk"))
        .arg("--present")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("xgameruntime.dll"));
}

fn frame(message: Message) -> (u64, u32, u32, u64, [u8; 32], Vec<u8>) {
    match message {
        Message::Frame {
            sequence,
            width,
            height,
            presented_ns,
            sha256,
            rgba,
        } => (sequence, width, height, presented_ns, sha256, rgba),
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[test]
fn guest_frames_stream_to_a_live_host_with_verified_pixels() {
    let mut session = Session::start("authored-session");
    session.read_magic();
    assert_eq!(session.read_message(), Message::Ready);

    let mut last_presented = 0;
    for (input, expected) in [(10u32, 1u64), (21, 2), (10, 3)] {
        session.send(input);
        let (sequence, width, height, presented_ns, sha256, rgba) = frame(session.read_message());
        assert_eq!(sequence, expected);
        assert_eq!((width, height), (4, 3));
        // The supervisor's monotonic clock never runs backwards.
        assert!(
            presented_ns >= last_presented,
            "presented_ns went backwards: {presented_ns} < {last_presented}"
        );
        last_presented = presented_ns;
        // The SHA-256 covers the exact pixels the host will draw.
        assert_eq!(sha256, <[u8; 32]>::from(Sha256::digest(&rgba)));
    }

    session.close_input();
    assert_eq!(session.read_message(), Message::Done { frames: 3 });
    assert!(session.finish().success());
}

#[test]
fn a_larger_guest_resolution_is_transported_without_resampling() {
    let mut session = Session::start("authored-session-large-frame");
    session.read_magic();
    assert_eq!(session.read_message(), Message::Ready);
    session.send(7);
    let (sequence, width, height, _, sha256, rgba) = frame(session.read_message());
    assert_eq!(sequence, 1);
    assert!(
        width > 4 && height > 3,
        "the large-frame guest should exceed the default 4x3 size: {width}x{height}"
    );
    assert_eq!(rgba.len(), (width * height * 4) as usize);
    assert_eq!(sha256, <[u8; 32]>::from(Sha256::digest(&rgba)));
    session.close_input();
    assert_eq!(session.read_message(), Message::Done { frames: 1 });
    assert!(session.finish().success());
}
