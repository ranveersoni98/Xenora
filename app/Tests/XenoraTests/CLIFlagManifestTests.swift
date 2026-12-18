// SPDX-License-Identifier: GPL-3.0-or-later
//
// The CLI flag manifest: generic rendering metadata, argument/environment
// serialization, validation and profile round-tripping. No test names a
// hand-written editor; they all go through the manifest-driven paths.

import Foundation
import Testing
@testable import Xenora

struct CLIFlagManifestTests {
    private var catalog: CLIFlagCatalog { .shared }

    @Test func manifestLoadsFromTheAppBundle() throws {
        #expect(catalog.loadError == nil)
        let manifest = try #require(catalog.manifest)
        #expect(manifest.schemaVersion == 1)
        #expect(!manifest.options.isEmpty)
        #expect(!manifest.groups.isEmpty)
        #expect(manifest.command == "xenora run")
    }

    @Test func idsAreUniqueAndGroupsResolve() throws {
        let manifest = try #require(catalog.manifest)
        #expect(Set(manifest.options.map(\.id)).count == manifest.options.count)
        let groups = Set(manifest.groups.map(\.id))
        for option in manifest.options {
            #expect(groups.contains(option.group), "\(option.id) names an unknown group")
            #expect(option.flag != nil || option.env != nil)
        }
    }

    @Test func genericControlsCoverTogglesPickersAndText() throws {
        #expect(catalog.option("run.present-window")?.control == .toggle)
        let backend = try #require(catalog.option("run.graphics-backend")?.control)
        if case let .picker(choices, _) = backend {
            #expect(choices.map(\.value) == ["reference", "metal"])
        } else {
            Issue.record("--graphics-backend should be a picker")
        }
        let textureCache = try #require(catalog.option("env.XENORA_TEXTURE_CACHE")?.control)
        if case .text = textureCache {
            // expected
        } else {
            Issue.record("XENORA_TEXTURE_CACHE should be a text field")
        }
        let jitCache = try #require(catalog.option("env.XENORA_JIT_CACHE_MIB")?.control)
        if case let .number(_, minimum, maximum) = jitCache {
            #expect(minimum == 1)
            #expect(maximum == nil)
        } else {
            Issue.record("XENORA_JIT_CACHE_MIB should be a bounded number")
        }
        let comInproc = try #require(catalog.option("run.com-inproc")?.control)
        if case let .fields(fields) = comInproc {
            #expect(fields == ["CLSID", "module.dll"])
        } else {
            Issue.record("--com-inproc should render two fields")
        }
    }

    @Test func argumentsFollowManifestOrderAndSkipDisabledOptions() throws {
        var values: [String: ManifestOptionValue] = [:]
        values["run.no-wall-limit"] = ManifestOptionValue(enabled: true)
        values["run.metalfx"] = ManifestOptionValue(enabled: true, values: ["temporal"])
        values["run.controller"] = ManifestOptionValue(enabled: true)
        values["run.pixels"] = ManifestOptionValue(enabled: false)
        let arguments = catalog.arguments(for: values)
        #expect(arguments.contains("--no-wall-limit"))
        #expect(arguments.contains("--metalfx"))
        #expect(arguments.contains("temporal"))
        // A bare optional-value flag emits no value token.
        #expect(arguments.contains("--controller"))
        #expect(!arguments.contains("--pixels"))
        let metalfx = try #require(arguments.firstIndex(of: "--metalfx"))
        #expect(arguments[metalfx + 1] == "temporal")
    }

    @Test func environmentUsesOnOffValues() {
        var values: [String: ManifestOptionValue] = [:]
        values["env.XENORA_THREADS"] = ManifestOptionValue(enabled: true, values: ["host"])
        values["env.XENORA_HOST_QOS"] = ManifestOptionValue(enabled: false)
        let environment = catalog.environment(for: values)
        #expect(environment["XENORA_THREADS"] == "host")
        // The opt-out variable writes 0 when off and disappears when on.
        #expect(environment["XENORA_HOST_QOS"] == "0")
        values["env.XENORA_HOST_QOS"] = ManifestOptionValue(enabled: true)
        #expect(catalog.environment(for: values)["XENORA_HOST_QOS"] == nil)
    }

    @Test func validationRejectsBadEnumsNumbersAndMissingValues() {
        var values: [String: ManifestOptionValue] = [:]
        values["run.graphics-backend"] = ManifestOptionValue(enabled: true, values: ["vulkan"])
        #expect(catalog.validationError(for: values) != nil)

        values = [:]
        values["env.XENORA_JIT_CACHE_MIB"] = ManifestOptionValue(enabled: true, values: ["0"])
        #expect(catalog.validationError(for: values) != nil)

        values = [:]
        values["run.width"] = ManifestOptionValue(enabled: true, values: ["4097"])
        #expect(catalog.validationError(for: values) != nil)

        values = [:]
        values["run.width"] = ManifestOptionValue(enabled: true)
        #expect(catalog.validationError(for: values) != nil)

        values = [:]
        values["run.no-wall-limit"] = ManifestOptionValue(enabled: true)
        values["run.wall-seconds"] = ManifestOptionValue(enabled: true, values: ["30"])
        #expect(catalog.validationError(for: values) != nil)

        values = [:]
        values["run.metalfx"] = ManifestOptionValue(enabled: true, values: ["spatial"])
        values["run.metalfx-temporal"] = ManifestOptionValue(enabled: true)
        #expect(catalog.validationError(for: values) != nil)
    }

    @Test func launchConfigurationSerializesManifestOptions() {
        var configuration = LaunchConfiguration()
        configuration.manifestOptions = [
            "run.no-wall-limit": ManifestOptionValue(enabled: true),
            "run.metalfx": ManifestOptionValue(enabled: true, values: ["interpolation"]),
        ]
        let arguments = configuration.arguments()
        #expect(arguments.contains("--no-wall-limit"))
        #expect(arguments.contains("--metalfx"))
        #expect(arguments.contains("interpolation"))
    }

    @Test func manifestOptionsRoundTripThroughAProfile() throws {
        var profile = LaunchProfile(name: "Manifest")
        profile.advanced.manifestOptions = [
            "run.no-wall-limit": ManifestOptionValue(enabled: true),
        ]
        let data = try profile.jsonData(includeGuestEnvironmentValues: false)
        let decoded = try LaunchProfile.decode(data)
        #expect(decoded.advanced.manifestOptions?["run.no-wall-limit"]?.enabled == true)
    }

    @Test func oldProfilesWithoutManifestOptionsStillDecode() throws {
        var profile = LaunchProfile(name: "Old")
        profile.advanced.maxSteps = 5
        let data = try profile.jsonData(includeGuestEnvironmentValues: false)
        // An unset manifest field is omitted, exactly as older builds encoded it.
        #expect(!String(decoding: data, as: UTF8.self).contains("manifestOptions"))
        let decoded = try LaunchProfile.decode(data)
        #expect(decoded.advanced.manifestOptions == nil)
        #expect(decoded.advanced.maxSteps == 5)
    }
}

@MainActor
struct ManifestEnvironmentStoreTests {
    @Test func valuesPersistAndRenderIntoTheEnvironment() throws {
        let suite = "xenora-manifest-env-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let store = ManifestEnvironmentStore(defaults: defaults)
        store.values["env.XENORA_THREADS"] = ManifestOptionValue(enabled: true, values: ["concurrent"])
        #expect(store.environment()["XENORA_THREADS"] == "concurrent")

        let reopened = ManifestEnvironmentStore(defaults: defaults)
        #expect(reopened.values["env.XENORA_THREADS"]?.values == ["concurrent"])
        #expect(reopened.environment()["XENORA_THREADS"] == "concurrent")

        reopened.reset()
        #expect(reopened.values.isEmpty)
        #expect(ManifestEnvironmentStore(defaults: defaults).values.isEmpty)
    }

    @Test func everySettingsPaneBuildsFromTheManifest() throws {
        let suite = "xenora-settings-panes-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let directory = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("xenora-settings-library-\(UUID().uuidString)", isDirectory: true)
        let app = AppModel(
            defaults: defaults,
            runtime: RuntimeProbe(abiVersion: 0, status: 0, sections: 0, entryRVA: 0),
            capabilities: nil,
            library: LibraryModel(store: LibraryStore(directory: directory), autoload: false)
        )
        for section in XenoraSettingsSection.allCases {
            _ = XenoraSettingsView(app: app, initialSection: section).body
        }
    }
}
