// SPDX-License-Identifier: GPL-3.0-or-later
import Foundation
import Testing
@testable import Xenora

struct LaunchConfigurationTests {
    @Test func presentationMemoryTracksWindowSize() {
        var config = LaunchConfiguration()
        #expect(config.windowPoolBytes == nil)
        config.presentWindow = true
        #expect(config.windowPoolBytes == 11_059_200)
        config.resolution = "720p"
        #expect(config.validationError(backend: "metal") == nil)
        #expect(config.windowPoolBytes == 11_059_200)
        config.resolution = "1440p"
        #expect(config.windowPoolBytes == 44_236_800)
        config.width = 800
        #expect(config.windowPoolBytes == nil)
        config.resolution = nil
        config.height = 600
        #expect(config.windowPoolBytes == 5_760_000)
        config.fullscreen = true
        #expect(config.windowPoolBytes == nil)
    }

    @Test func emptyConfigurationEmitsNothing() {
        #expect(LaunchConfiguration().arguments().isEmpty)
        #expect(LaunchConfiguration().validationError(backend: "reference") == nil)
    }

    @Test func serializesSetOptionsInStableOrderAndOmitsUnset() {
        var config = LaunchConfiguration()
        config.microsoftGameConfigPath = "/tmp dir/MicrosoftGame.config"
        config.provisionedModules = [ProvisionedModuleEntry(kind: .module, name: "a.dll", path: "/x/a.dll")]
        config.comInproc = [ComInprocEntry(clsid: "{11111111-2222-3333-4444-555555555555}", module: "server.dll")]
        config.fixtureData = [FixtureDataEntry(name: "data.xml", path: "/x/data.xml")]
        config.gdkRuntime = .synthetic
        config.privateExports = .privateExports
        config.maxSteps = 42
        config.wallSeconds = 30
        config.sha256 = String(repeating: "a", count: 64)
        config.maxExecutableBytes = 2048
        config.presentWindow = true
        config.resolution = "1440p"
        #expect(config.arguments() == [
            "--microsoft-game-config", "/tmp dir/MicrosoftGame.config",
            "--module", "a.dll=/x/a.dll",
            "--com-inproc", "{11111111-2222-3333-4444-555555555555}=server.dll",
            "--fixture-data", "data.xml=/x/data.xml",
            "--gdk-runtime", "synthetic",
            "--private-runtime-exports",
            "--max-steps", "42",
            "--wall-seconds", "30",
            "--sha256", String(repeating: "a", count: 64),
            "--max-executable-bytes", "2048",
            "--present-window",
            "--resolution", "1440p",
        ])
        #expect(config.validationError(backend: "metal") == nil)
    }

    @Test func noneEnumsAreOmittedNotSerialized() {
        var config = LaunchConfiguration()
        config.gdkRuntime = GdkRuntimeMode.none
        config.runtimeFixture = RuntimeFixtureMode.none
        config.privateExports = PrivateRuntimeExportsMode.none
        #expect(config.arguments().isEmpty)
    }

    @Test func validationMirrorsRunnerRules() {
        var config = LaunchConfiguration()
        config.runtimeFixture = .diagnostics
        #expect(config.validationError(backend: "reference") != nil) // needs synthetic

        config = LaunchConfiguration()
        config.gdkRuntime = .synthetic
        config.runtimeFixture = .diagnostics
        config.privateExports = .refuseExports
        #expect(config.validationError(backend: "reference") != nil) // exclusive

        config = LaunchConfiguration()
        config.presentWindow = true
        #expect(config.validationError(backend: "reference") != nil)
        #expect(config.validationError(backend: "metal") == nil)

        config = LaunchConfiguration()
        config.width = 1280
        #expect(config.validationError(backend: "metal") != nil) // height missing
        config.height = 720
        config.resolution = "1080p"
        #expect(config.validationError(backend: "metal") != nil) // conflict

        config = LaunchConfiguration()
        config.wallSeconds = 3601
        #expect(config.validationError(backend: "reference") != nil)
        config.wallSeconds = 0
        #expect(config.validationError(backend: "reference") != nil)

        config = LaunchConfiguration()
        config.sha256 = "xyz"
        #expect(config.validationError(backend: "reference") != nil)

        config = LaunchConfiguration()
        config.fixtureData = [FixtureDataEntry(name: ".hidden.xml", path: "/x")]
        #expect(config.validationError(backend: "reference") != nil)
        config.fixtureData = [FixtureDataEntry(name: "ok.exe", path: "/x")]
        #expect(config.validationError(backend: "reference") != nil) // bad suffix

        config = LaunchConfiguration()
        config.comInproc = [ComInprocEntry(clsid: "not-a-guid", module: "a.dll")]
        #expect(config.validationError(backend: "reference") != nil)
        config.comInproc = [ComInprocEntry(clsid: "{00000000-0000-0000-0000-000000000000}", module: "a.dll")]
        #expect(config.validationError(backend: "reference") != nil) // zero CLSID
    }

    @Test func shellQuotingHandlesSpacesQuotesAndEmpty() {
        #expect(LaunchConfiguration.shellQuote("plain") == "plain")
        #expect(LaunchConfiguration.shellQuote("/tmp/My File.exe") == "'/tmp/My File.exe'")
        #expect(LaunchConfiguration.shellQuote("") == "''")
        #expect(LaunchConfiguration.shellQuote("it's") == "'it'\\''s'")
        #expect(LaunchConfiguration.shellPreview(executable: "xenora", arguments: ["run", "--pe", "/tmp/a b.exe"])
                == "xenora run --pe '/tmp/a b.exe'")
    }

    @Test func runnerArgumentsCarryAdvancedOptions() {
        let file = URL(fileURLWithPath: "/tmp/with space/café.exe")
        var advanced = LaunchConfiguration()
        advanced.wallSeconds = 60
        advanced.gdkRuntime = .synthetic
        let args = ProgramRunner.arguments(for: file, trace: false, programArguments: ["--flag", ""],
                                           advanced: advanced)
        #expect(args == ["run", "--experimental", "--pe", file.path,
                         "--gdk-runtime", "synthetic", "--wall-seconds", "60",
                         "--", "--flag", ""])
    }

    @Test func sha256HelperReadsFilesWithSpacesAndUnicode() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("xenora nexus café", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("fixture test.exe")
        try Data("abc".utf8).write(to: file)
        // SHA-256("abc") is the well-known NIST vector.
        #expect(try LaunchConfiguration.sha256Hex(ofFileAt: file)
                == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    }

    @Test func cancellationTokenTerminatesRegisteredProcess() async throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sleep")
        process.arguments = ["30"]
        try process.run()
        let token = ProgramCancellationToken()
        token.register(process)
        #expect(process.isRunning)
        token.cancel()
        #expect(token.isCancelled)
        for _ in 0..<50 where process.isRunning {
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        #expect(!process.isRunning)
    }
}

@MainActor
struct LaunchProfileTests {
    @Test func profileRoundTripsThroughJSON() throws {
        let model = ProgramRunModel()
        model.advanced.wallSeconds = 45
        model.advanced.gdkRuntime = .synthetic
        model.graphicsBackend = .metal
        _ = model.addArgument(); model.arguments[0].value = "héllo world"
        var env = GuestEnvironmentEntry(); env.name = "MODE"; env.value = "secret-value"
        model.guestEnvironment = [env]
        model.traceOverride = true

        let profile = model.makeProfile(name: "Round trip")
        let data = try profile.jsonData(includeGuestEnvironmentValues: true)
        let decoded = try LaunchProfile.decode(data)
        #expect(decoded.advanced.wallSeconds == 45)
        #expect(decoded.guestEnvironment.first?.value == "secret-value")
        #expect(decoded.programArguments == ["héllo world"])

        let fresh = ProgramRunModel()
        #expect(fresh.applyProfile(decoded) == nil)
        #expect(fresh.advanced.gdkRuntime == .synthetic)
        #expect(fresh.graphicsBackend == .metal)
        #expect(fresh.traceOverride == true)
        #expect(fresh.workerArguments == ["héllo world"])
        #expect(fresh.guestEnvironment.first?.name == "MODE")
    }

    @Test func exportRedactsGuestEnvironmentValuesByDefault() throws {
        var profile = LaunchProfile(name: "Redact")
        profile.guestEnvironment = [(name: "TOKEN", value: "hunter2")]
        let data = try profile.jsonData(includeGuestEnvironmentValues: false)
        let text = String(decoding: data, as: UTF8.self)
        #expect(!text.contains("hunter2"))
        #expect(text.contains("REDACTED"))
        let included = try LaunchProfile(name: "Keep").jsonData(includeGuestEnvironmentValues: true)
        #expect(!String(decoding: included, as: UTF8.self).contains("REDACTED"))
        _ = data
    }

    @Test func unsupportedSchemaVersionIsRejected() throws {
        let json = #"{"schemaVersion":99,"name":"Future"}"#
        #expect(throws: (any Error).self) {
            try LaunchProfile.decode(Data(json.utf8))
        }
    }

    @Test func applyProfileRejectsInvalidAdvancedWithoutApplying() {
        var profile = LaunchProfile(name: "Bad")
        profile.advanced.presentWindow = true
        profile.graphicsBackend = "reference"
        let model = ProgramRunModel()
        #expect(model.applyProfile(profile) != nil)
        #expect(model.advanced.presentWindow == false)
    }

    @Test func profileStorePersistsAndImports() throws {
        let defaults = UserDefaults(suiteName: "NexusTests.\(UUID().uuidString)")!
        let store = LaunchProfileStore(defaults: defaults)
        var profile = LaunchProfile(name: "Stored")
        profile.advanced.maxSteps = 7
        store.save(profile)
        let reloaded = LaunchProfileStore(defaults: defaults)
        #expect(reloaded.profiles.first?.advanced.maxSteps == 7)
        let exported = try reloaded.exportJSON(profile: reloaded.profiles[0], includeGuestEnvironmentValues: false)
        let imported = try reloaded.importJSON(exported)
        #expect(imported.name == "Stored")
    }

    @Test func modelValidationBlocksInvalidAdvancedLaunch() {
        let model = ProgramRunModel(worker: { _, _, _, _, _, _, _, _ in
            ProgramRunResult(exitStatus: 0, guestExitStatus: nil, standardOutput: "", standardError: "",
                             truncated: false, lastStage: nil, launchError: nil, hostMilliseconds: 0)
        })
        model.advanced.presentWindow = true // requires metal, backend is reference
        let url = URL(fileURLWithPath: "/nonexistent/app.exe")
        #expect(model.run(url, trace: false) == nil)
    }
}

struct AuthoredAdvancedConfigurationTests {
    @Test func peSessionArgumentsIncludeAdvancedPinsAndLimits() throws {
        var config = AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/app.exe")),
            companions: [AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/a.dll"))],
            backend: .metal,
            deterministicClock: false,
            sha256: String(repeating: "b", count: 64),
            packageDigests: [String(repeating: "c", count: 64)],
            startupFiles: [StartupFileEntry(guestPath: "C:\\data.txt", hostPath: "/tmp/data.txt")],
            gdkRuntimeSynthetic: true,
            phaseSeconds: 20,
            maxSteps: 500,
            frameProfile: true)
        let args = try config.arguments()
        #expect(args.contains("--sha256"))
        #expect(args.contains(String(repeating: "c", count: 64)))
        #expect(args.contains("--startup-file"))
        #expect(args.contains("--gdk-runtime"))
        #expect(args.contains("--phase-seconds"))
        #expect(args.contains("--frame-profile"))
        #expect(!args.contains("--deterministic-clock"))
        config.packageDigests = ["not-hex"]
        #expect(throws: (any Error).self) { try config.arguments() }
        config.packageDigests = []
        config.phaseSeconds = 61
        #expect(throws: (any Error).self) { try config.arguments() }
    }
}
