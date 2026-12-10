// SPDX-License-Identifier: GPL-3.0-or-later
import Foundation
import Testing
@testable import Xenora

struct ToolsCommandTests {
    @Test func doctorArguments() {
        #expect(ToolCommands.doctor() == ["doctor"])
        #expect(ToolCommands.doctor(json: true, verbose: true, selfTest: true,
                                     pe: URL(fileURLWithPath: "/tmp/a.exe"),
                                     saveDir: URL(fileURLWithPath: "/tmp/saves"))
                == ["doctor", "--json", "--verbose", "--self-test", "--pe", "/tmp/a.exe", "--save-dir", "/tmp/saves"])
        #expect(ToolCommands.info() == ["info"])
        #expect(ToolCommands.demo() == ["demo"])
    }

    @Test func profilesAndSavesArguments() {
        let root = URL(fileURLWithPath: "/tmp/root dir")
        #expect(ToolCommands.profilesList(root: root) == ["profiles", "list", "--root", "/tmp/root dir"])
        #expect(ToolCommands.profilesInspect(key: "k1", root: root)
                == ["profiles", "inspect", "k1", "--root", "/tmp/root dir"])
        #expect(ToolCommands.profilesCreate(key: "k1", displayName: "Ada", locale: "en-US", region: "US", root: root)
                == ["profiles", "create", "k1", "--display-name", "Ada", "--locale", "en-US", "--region", "US", "--root", "/tmp/root dir"])
        let file = URL(fileURLWithPath: "/tmp/backup.xnsv")
        #expect(ToolCommands.savesList(root: root, session: "s1")
                == ["saves", "list", "--root", "/tmp/root dir", "--session", "s1"])
        #expect(ToolCommands.savesBackup(container: "slot", file: file, previous: true, root: root)
                == ["saves", "backup", "--container", "slot", "--file", "/tmp/backup.xnsv", "--previous", "--root", "/tmp/root dir"])
        #expect(ToolCommands.savesRestore(container: "slot", file: file)
                == ["saves", "restore", "--container", "slot", "--file", "/tmp/backup.xnsv"])
    }

    @Test func presentProbeShadersImportsArguments() {
        #expect(ToolCommands.present() == ["present", "--mode", "headless", "--frames", "120"])
        #expect(ToolCommands.present(mode: "window", resolution: "1440p", fullscreen: true, frames: 60)
                == ["present", "--mode", "window", "--resolution", "1440p", "--fullscreen", "--frames", "60"])
        #expect(ToolCommands.probe(pe: URL(fileURLWithPath: "/tmp/a.exe"))
                == ["probe", "--pe", "/tmp/a.exe"])
        #expect(ToolCommands.shadersCoverage(json: true) == ["shaders", "coverage", "--json"])
        #expect(ToolCommands.shadersInspect(URL(fileURLWithPath: "/tmp/s.bin"))
                == ["shaders", "inspect", "/tmp/s.bin"])
        #expect(ToolCommands.importsSync(check: true) == ["imports", "sync", "--check"])
        #expect(ToolCommands.importsGenerate(csv: URL(fileURLWithPath: "/tmp/m.csv"), check: true)
                == ["imports", "generate", "--csv", "/tmp/m.csv", "--check"])
        #expect(ToolCommands.importsMetadataSync() == ["imports", "metadata", "sync"])
        #expect(ToolCommands.importsVerify() == ["imports", "verify"])
    }

    @Test func sessionArguments() {
        #expect(ToolCommands.sessionRun() == ["--workload", "persistent", "--backend", "metal"])
        #expect(ToolCommands.sessionRun(workload: "reopen", backend: "reference", steps: 10,
                                        directions: ["left", "right"])
                == ["--workload", "reopen", "--backend", "reference", "--steps", "10", "left", "right"])
        #expect(ToolCommands.sessionInteractive() == ["--workload", "persistent", "--backend", "metal", "--interactive"])
    }

    @Test func audioSettingsEnvironmentOverrides() {
        #expect(AudioOutputSettings().environmentOverrides().isEmpty)
        var settings = AudioOutputSettings(output: "offline", interpolation: "cubic")
        #expect(settings.environmentOverrides() == ["XENORA_AUDIO_OUTPUT": "offline", "XENORA_AUDIO_INTERPOLATION": "cubic"])
        let child = settings.childEnvironment(base: ["PATH": "/usr/bin"])
        #expect(child["PATH"] == "/usr/bin")
        #expect(child["XENORA_AUDIO_OUTPUT"] == "offline")
        settings.output = nil
        #expect(settings.environmentOverrides()["XENORA_AUDIO_OUTPUT"] == nil)
    }
}

struct InteractiveToolProcessTests {
    @Test func streamsLinesThroughChildStdinAndStopsCleanly() async throws {
        // /bin/cat stands in for xenora-session --interactive: same line-in/line-out shape.
        let process = InteractiveToolProcess()
        final class Box: @unchecked Sendable {
            let lock = NSLock()
            var text = ""
        }
        let box = Box()
        let started = expectationSignal()
        let error = process.start(binary: URL(fileURLWithPath: "/bin/cat"), arguments: [],
                                  environment: ProcessInfo.processInfo.environment) { _, data in
            box.lock.lock()
            box.text += String(decoding: data, as: UTF8.self)
            box.lock.unlock()
            started.signal()
        }
        #expect(error == nil)
        process.writeLine("left")
        process.writeLine("right")
        // Wait briefly for echoed lines (cat echoes stdin to stdout).
        for _ in 0..<50 {
            box.lock.lock(); let snapshot = box.text; box.lock.unlock()
            if snapshot.contains("left") && snapshot.contains("right") { break }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        box.lock.lock(); let finalText = box.text; box.lock.unlock()
        #expect(finalText.contains("left"))
        #expect(finalText.contains("right"))
        process.stop()
        #expect(!process.isRunning)
    }

    private func expectationSignal() -> DispatchSemaphore { DispatchSemaphore(value: 0) }
}

struct DoctorReportTests {
    /// Minimal schema-v1 report mirroring crates/cli/src/doctor.rs output shape.
    private let sample = """
    {"schema_version":1,"xenora_version":"0.1.0","target":"aarch64-macos","debug_assertions":false,\
    "facts":{"metal_default_device":"Apple M5","coreaudio_device_count":2,"build_dirty":false},\
    "checks":[{"section":"host","name":"macOS","status":"PASS","detail":"27.3"},\
    {"section":"audio","name":"output backend","status":"FAIL","detail":"invalid XENORA_AUDIO_OUTPUT"}],\
    "summary":{"pass":1,"warn":0,"fail":1,"skip":0,"unknown":0}}
    """

    @Test func parsesSchemaOneReport() {
        let report = DoctorReport.parse(sample)
        #expect(report?.schemaVersion == 1)
        #expect(report?.summary.fail == 1)
        #expect(report?.checks.count == 2)
        #expect(report?.checks[1].status == "FAIL")
        #expect(report?.facts["metal_default_device"]?.display == "Apple M5")
        #expect(report?.facts["coreaudio_device_count"]?.display == "2")
        #expect(report?.facts["build_dirty"]?.display == "false")
    }

    @Test func rejectsNonJSONAndWrongShape() {
        #expect(DoctorReport.parse("not json") == nil)
        #expect(DoctorReport.parse(#"{"schema_version":1}"#) == nil)
    }
}
