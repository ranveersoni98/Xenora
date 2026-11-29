// SPDX-License-Identifier: GPL-3.0-or-later
import Foundation
import Testing
@testable import Xenora

@MainActor
struct ProgramRunModelTests {
    private struct Invocation: Equatable, Sendable {
        let url: URL
        let trace: Bool
        let arguments: [String]
        let standardInput: URL?
        let guestFileExport: ProgramGuestFileExport?
        let companionDLLs: [URL]
        let graphicsBackend: AuthoredPESessionBackend
        let guestEnvironment: [GuestEnvironmentEntry]
    }

    private actor InvocationLog {
        private(set) var entries: [Invocation] = []

        func append(_ invocation: Invocation) {
            entries.append(invocation)
        }
    }

    @Test func keepsTheWorkerOccupiedWhenTheSelectionChanges() async throws {
        let firstURL = URL(fileURLWithPath: "/nonexistent/first.exe")
        let blockedURL = URL(fileURLWithPath: "/nonexistent/blocked.exe")
        let nextURL = URL(fileURLWithPath: "/nonexistent/next.exe")
        let firstInput = URL(fileURLWithPath: "/nonexistent/first input.dat")
        let editedInput = URL(fileURLWithPath: "/nonexistent/edited input.dat")
        let firstExport = ProgramGuestFileExport(
            guestPath: #"C:\Output Files\first.bin"#,
            destination: URL(fileURLWithPath: "/nonexistent/first output.dat")
        )
        let editedDestination = URL(fileURLWithPath: "/nonexistent/edited output.dat")
        let firstOutcome = outcome(output: "previous selection", status: 23)
        let nextOutcome = outcome(output: "current selection", status: 0)
        let firstStarted = AsyncStream<Void>.makeStream()
        let firstGate = AsyncStream<Void>.makeStream()
        let nextGate = AsyncStream<Void>.makeStream()
        defer {
            firstStarted.continuation.finish()
            firstGate.continuation.finish()
            nextGate.continuation.finish()
        }
        let invocations = InvocationLog()
        let model = ProgramRunModel(worker: { url, trace, arguments, standardInput, guestFileExport, companionDLLs, graphicsBackend, guestEnvironment in
            await invocations.append(Invocation(
                url: url, trace: trace, arguments: arguments, standardInput: standardInput,
                guestFileExport: guestFileExport, companionDLLs: companionDLLs,
                graphicsBackend: graphicsBackend, guestEnvironment: guestEnvironment
            ))
            switch url {
            case firstURL:
                firstStarted.continuation.yield(())
                var gate = firstGate.stream.makeAsyncIterator()
                _ = await gate.next()
                return firstOutcome
            case nextURL:
                var gate = nextGate.stream.makeAsyncIterator()
                _ = await gate.next()
                return nextOutcome
            default:
                return firstOutcome
            }
        })

        _ = model.addArgument()
        model.arguments[0].value = "  first argument  "
        _ = model.addArgument()
        #expect(model.standardInput == nil)
        model.standardInput = firstInput
        model.guestFilePath = firstExport.guestPath
        model.guestFileDestination = firstExport.destination
        let first = try #require(model.run(firstURL, trace: true))
        model.arguments[0].value = "edited argument"
        model.standardInput = editedInput
        model.guestFilePath = #"C:\edited.bin"#
        model.guestFileDestination = editedDestination
        var started = firstStarted.stream.makeAsyncIterator()
        _ = await started.next()
        #expect(model.running)
        #expect(model.fileName == "first.exe")
        let blockedBeforeClear = model.run(blockedURL, trace: false)
        #expect(blockedBeforeClear == nil)
        #expect(model.fileName == "first.exe")

        model.clear()
        #expect(model.running)
        #expect(model.fileName == nil)
        #expect(model.result == nil)
        #expect(model.standardInput == nil)
        #expect(model.guestFilePath.isEmpty)
        #expect(model.guestFileDestination == nil)
        let blockedAfterClear = model.run(blockedURL, trace: false)
        #expect(blockedAfterClear == nil)
        #expect(model.fileName == nil)

        firstGate.continuation.finish()
        await first.value
        _ = await blockedBeforeClear?.value
        _ = await blockedAfterClear?.value
        #expect(!model.running)
        #expect(model.fileName == nil)
        #expect(model.result == nil)
        let firstInvocation = Invocation(
            url: firstURL, trace: true, arguments: ["  first argument  ", ""], standardInput: firstInput,
            guestFileExport: firstExport, companionDLLs: [], graphicsBackend: .reference, guestEnvironment: []
        )
        #expect(await invocations.entries == [firstInvocation])

        let next = try #require(model.run(nextURL, trace: false))
        #expect(model.running)
        #expect(model.fileName == "next.exe")
        #expect(model.result == nil)
        nextGate.continuation.finish()
        await next.value
        #expect(!model.running)
        #expect(model.fileName == "next.exe")
        #expect(model.result == nextOutcome)
        let nextInvocation = Invocation(
            url: nextURL, trace: false, arguments: ["edited argument", ""], standardInput: nil,
            guestFileExport: nil, companionDLLs: [], graphicsBackend: .reference, guestEnvironment: []
        )
        #expect(await invocations.entries == [firstInvocation, nextInvocation])
    }

    @Test func aLaunchFailureLeavesTheSlotAvailableForRetry() async throws {
        let url = URL(fileURLWithPath: "/nonexistent/retry.exe")
        let failure = ProgramRunResult(
            exitStatus: nil, guestExitStatus: nil, standardOutput: "", standardError: "", truncated: false,
            lastStage: nil, launchError: "runner not found", hostMilliseconds: 1
        )
        let model = ProgramRunModel(worker: { _, _, _, _, _, _, _, _ in failure })
        for _ in 0..<2 {
            let run = try #require(model.run(url, trace: false))
            await run.value
            #expect(model.result == failure)
            #expect(!model.running)
        }
    }

    @Test func incompleteOrInvalidExportSelectionCannotStartTheWorker() async throws {
        let program = URL(fileURLWithPath: "/nonexistent/guest.exe")
        let destination = URL(fileURLWithPath: "/nonexistent/host output.bin")
        let invocations = InvocationLog()
        let successfulRun = outcome(output: "ran", status: 0)
        let model = ProgramRunModel(worker: { url, trace, arguments, standardInput, guestFileExport, companionDLLs, graphicsBackend, guestEnvironment in
            await invocations.append(Invocation(
                url: url, trace: trace, arguments: arguments, standardInput: standardInput,
                guestFileExport: guestFileExport, companionDLLs: companionDLLs,
                graphicsBackend: graphicsBackend, guestEnvironment: guestEnvironment
            ))
            return successfulRun
        })

        model.guestFilePath = #"C:\guest.bin"#
        #expect(model.guestFileExportError != nil)
        #expect(model.run(program, trace: false) == nil)
        model.guestFileDestination = destination
        model.guestFilePath = "relative.bin"
        #expect(model.guestFileExportError != nil)
        #expect(model.run(program, trace: false) == nil)

        model.guestFilePath = #"c:/Guest Files/guest.bin"#
        #expect(model.guestFileExportError == nil)
        let run = try #require(model.run(program, trace: false))
        await run.value
        #expect(await invocations.entries == [Invocation(
            url: program, trace: false, arguments: [], standardInput: nil,
            guestFileExport: ProgramGuestFileExport(
                guestPath: #"c:/Guest Files/guest.bin"#, destination: destination
            ), companionDLLs: [], graphicsBackend: .reference, guestEnvironment: []
        )])
    }

    @Test func snapshotsCompanionsBackendAndGuestEnvironmentAtLaunch() async throws {
        let directory = try selectionDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let firstRoot = try selection("first.exe", in: directory)
        let nextRoot = try selection("next.exe", in: directory)
        let first = try selection("zeta.dll", in: directory)
        let second = try selection("alpha.dll", in: directory)
        let invocations = InvocationLog()
        let successfulRun = outcome(output: "ran", status: 0)
        let model = ProgramRunModel(worker: { url, trace, arguments, standardInput, guestFileExport, companionDLLs, graphicsBackend, guestEnvironment in
            await invocations.append(Invocation(
                url: url, trace: trace, arguments: arguments, standardInput: standardInput,
                guestFileExport: guestFileExport, companionDLLs: companionDLLs,
                graphicsBackend: graphicsBackend, guestEnvironment: guestEnvironment
            ))
            return successfulRun
        })

        model.addCompanionDLLs([first], for: firstRoot)
        model.addCompanionDLLs([second], for: firstRoot)
        #expect(model.companionSelectionError == nil)
        #expect(model.companionDLLs == [first, second])
        #expect(model.graphicsBackend == .reference)
        model.graphicsBackend = .metal
        let variables = [GuestEnvironmentEntry(name: "APP_LABEL", value: "one=two")]
        model.guestEnvironment = variables
        let run = try #require(model.run(firstRoot, trace: false))
        model.guestEnvironment[0].value = "changed"
        model.clear()
        #expect(model.guestEnvironment.isEmpty)
        #expect(model.graphicsBackend == .metal)
        model.graphicsBackend = .reference
        #expect(model.companionDLLs.isEmpty)
        #expect(model.companionSelectionError == nil)
        await run.value

        let next = try #require(model.run(nextRoot, trace: false))
        await next.value
        let entries = await invocations.entries
        #expect(entries.map(\.url) == [firstRoot, nextRoot])
        #expect(entries.map(\.companionDLLs) == [[first, second], []])
        #expect(entries.map(\.graphicsBackend) == [.metal, .reference])
        #expect(entries.map(\.guestEnvironment) == [variables, []])
    }

    @Test func invalidGuestEnvironmentCannotStartTheWorker() async throws {
        let program = URL(fileURLWithPath: "/fixtures/guest.exe")
        let invocations = InvocationLog()
        let success = outcome(output: "ran", status: 0)
        let model = ProgramRunModel(worker: { url, trace, arguments, input, export, companions, backend, environment in
            await invocations.append(Invocation(
                url: url, trace: trace, arguments: arguments, standardInput: input,
                guestFileExport: export, companionDLLs: companions,
                graphicsBackend: backend, guestEnvironment: environment
            ))
            return success
        })
        model.guestEnvironment = [GuestEnvironmentEntry(name: "not=a=name", value: "canary")]
        #expect(model.guestEnvironmentError != nil)
        #expect(model.run(program, trace: false) == nil)
        #expect(!model.running)
        #expect(await invocations.entries.isEmpty)

        let variables = [GuestEnvironmentEntry(name: "APP_MODE", value: "")]
        model.guestEnvironment = variables
        #expect(model.guestEnvironmentError == nil)
        let run = try #require(model.run(program, trace: false))
        await run.value
        #expect(await invocations.entries.map(\.guestEnvironment) == [variables])
        #expect(model.result == success)
    }

    @Test func rejectsCaseInsensitiveNameCollisionsWithoutMutatingPriorSelections() throws {
        let directory = try selectionDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let program = try selection("guest.exe", in: directory)
        let first = try selection("first/Helper.dll", in: directory)
        let second = try selection("Second.dll", in: directory)
        let conflicting = try selection("other/helper.DLL", in: directory)
        let newCompanion = try selection("Third.dll", in: directory)
        let model = ProgramRunModel()

        model.addCompanionDLLs([first, second], for: program)
        #expect(model.companionSelectionError == nil)
        model.addCompanionDLLs([newCompanion, conflicting], for: program)
        #expect(model.companionSelectionError != nil)
        #expect(model.companionDLLs == [first, second])

        model.removeCompanionDLL(conflicting)
        #expect(model.companionDLLs == [first, second])
        model.removeCompanionDLL(first)
        #expect(model.companionDLLs == [second])
        model.addCompanionDLLs([conflicting], for: program)
        #expect(model.companionSelectionError == nil)
        #expect(model.companionDLLs == [second, conflicting])
    }

    private func selectionDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        return directory.standardizedFileURL
    }

    private func selection(_ path: String, in directory: URL) throws -> URL {
        let file = directory.appendingPathComponent(path)
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data().write(to: file)
        return file
    }

    private func outcome(output: String, status: Int32) -> ProgramRunResult {
        ProgramRunResult(
            exitStatus: status,
            guestExitStatus: nil,
            standardOutput: output,
            standardError: "",
            truncated: false,
            lastStage: nil,
            launchError: nil,
            hostMilliseconds: 1
        )
    }
}
