// SPDX-License-Identifier: GPL-3.0-or-later
//
// Xenora controller probe (Campaign F, #942).
//
// Records what Apple's GameController framework reports for one physical
// controller, so Xenora's controller profiles can be checked against real
// hardware. It needs only the Xcode Command Line Tools:
//
//     swift controller-probe.swift            # guided run, about 3 minutes
//     swift controller-probe.swift --quick    # skip sticks, triggers and rumble
//     swift controller-probe.swift --virtual  # self-test with a virtual pad
//
// It writes controller-report-<time>.json next to where it runs and prints a
// summary. The report holds the controller's name, category, element names,
// measured ranges and which prompts were answered. It holds no serial number,
// account or other personal data.

import Foundation
import GameController
import CoreHaptics

// MARK: - Options

let arguments = Set(CommandLine.arguments.dropFirst())
let virtualMode = arguments.contains("--virtual")
let quickMode = arguments.contains("--quick")
let noHaptics = arguments.contains("--no-haptics") || virtualMode
if arguments.contains("--help") {
    print("usage: swift controller-probe.swift [--quick] [--no-haptics] [--virtual]")
    exit(0)
}

let promptSeconds: Double = virtualMode ? 0.3 : 8
let probeVersion = 1

// MARK: - Small helpers

func say(_ text: String) {
    print(text)
    fflush(stdout)
}

/// Runs the main run loop for `seconds`, so GameController can deliver values.
func pump(_ seconds: Double) {
    RunLoop.main.run(until: Date().addingTimeInterval(seconds))
}

/// Pumps until `done` returns true or the timeout passes. Returns whether it finished.
func wait(upTo seconds: Double, step: Double = 0.01, _ done: () -> Bool) -> Bool {
    let end = Date().addingTimeInterval(seconds)
    while Date() < end {
        if done() { return true }
        pump(step)
    }
    return done()
}

func sysctlString(_ name: String) -> String {
    var size = 0
    guard sysctlbyname(name, nil, &size, nil, 0) == 0, size > 0 else { return "unknown" }
    var bytes = [CChar](repeating: 0, count: size)
    guard sysctlbyname(name, &bytes, &size, nil, 0) == 0 else { return "unknown" }
    return String(cString: bytes)
}

func askYesNo(_ question: String) -> String {
    if virtualMode { return "skipped (virtual)" }
    say("\(question) [y/n, Enter to skip]")
    guard let line = readLine()?.trimmingCharacters(in: .whitespaces).lowercased() else { return "no answer" }
    switch line {
    case "y", "yes": return "yes"
    case "n", "no": return "no"
    default: return "skipped"
    }
}

// MARK: - Positional elements (the same names Xenora's profiles use)

/// Pressed positional elements of an extended gamepad, by Xenora element name.
func pressedElements(_ pad: GCExtendedGamepad) -> Set<String> {
    var pressed = Set<String>()
    func check(_ button: GCControllerButtonInput?, _ name: String) {
        if button?.isPressed == true { pressed.insert(name) }
    }
    check(pad.buttonA, "south")
    check(pad.buttonB, "east")
    check(pad.buttonX, "west")
    check(pad.buttonY, "north")
    check(pad.leftShoulder, "left-shoulder")
    check(pad.rightShoulder, "right-shoulder")
    check(pad.leftThumbstickButton, "left-stick")
    check(pad.rightThumbstickButton, "right-stick")
    check(pad.buttonMenu, "menu")
    check(pad.buttonOptions, "view")
    check(pad.buttonHome, "home")
    check(pad.dpad.up, "dpad-up")
    check(pad.dpad.down, "dpad-down")
    check(pad.dpad.left, "dpad-left")
    check(pad.dpad.right, "dpad-right")
    if let xbox = pad as? GCXboxGamepad {
        check(xbox.paddleButton1, "paddle1")
        check(xbox.paddleButton2, "paddle2")
        check(xbox.paddleButton3, "paddle3")
        check(xbox.paddleButton4, "paddle4")
        check(xbox.buttonShare, "share")
    }
    if pad.leftTrigger.isPressed { pressed.insert("left-trigger") }
    if pad.rightTrigger.isPressed { pressed.insert("right-trigger") }
    return pressed
}

/// Every pressed element of the controller's physical input profile, by the
/// framework's own element names. This catches buttons with no positional name.
func pressedProfileElements(_ controller: GCController) -> Set<String> {
    var pressed = Set<String>()
    for (name, button) in controller.physicalInputProfile.buttons where button.isPressed {
        pressed.insert(name)
    }
    return pressed
}

// MARK: - Finding the controller

say("Xenora controller probe v\(probeVersion)")
say("macOS \(ProcessInfo.processInfo.operatingSystemVersionString), \(sysctlString("machdep.cpu.brand_string"))")

GCController.shouldMonitorBackgroundEvents = true
let controller: GCController
if virtualMode {
    say("Virtual mode: using GCController.withExtendedGamepad(); no hardware is read.")
    controller = GCController.withExtendedGamepad()
} else {
    say("Connect the controller by USB or Bluetooth now. Waiting up to 60 seconds...")
    GCController.startWirelessControllerDiscovery {}
    var found: GCController?
    _ = wait(upTo: 60, step: 0.25) {
        found = GCController.controllers().first { $0.extendedGamepad != nil }
            ?? GCController.controllers().first
        return found != nil
    }
    GCController.stopWirelessControllerDiscovery()
    guard let first = found else {
        say("No controller was found. Check that it is paired in System Settings > Bluetooth, or plugged in, and run again.")
        exit(2)
    }
    controller = first
    if GCController.controllers().count > 1 {
        say("Note: \(GCController.controllers().count) controllers are connected; probing \"\(first.vendorName ?? "unnamed")\" only.")
    }
}

var report: [String: Any] = [
    "probe_version": probeVersion,
    "virtual": virtualMode,
    "date": ISO8601DateFormatter().string(from: Date()),
    "macos": ProcessInfo.processInfo.operatingSystemVersionString,
    "chip": sysctlString("machdep.cpu.brand_string"),
    "model": sysctlString("hw.model"),
]

// MARK: - Identity and capabilities

let pad = controller.extendedGamepad
let xbox = pad as? GCXboxGamepad
var identity: [String: Any] = [
    "vendor_name": controller.vendorName ?? NSNull(),
    "product_category": controller.productCategory,
    "has_extended_gamepad": pad != nil,
    "has_micro_gamepad": controller.microGamepad != nil,
    "extended_gamepad_class": pad.map { String(describing: type(of: $0)) } ?? NSNull(),
    "is_xbox_gamepad": xbox != nil,
    "has_paddles": xbox?.paddleButton1 != nil,
    "has_share": xbox?.buttonShare != nil,
    "has_home": pad?.buttonHome != nil,
    "has_options": pad?.buttonOptions != nil,
    "has_left_stick_button": pad?.leftThumbstickButton != nil,
    "has_right_stick_button": pad?.rightThumbstickButton != nil,
    "attached_to_device": controller.isAttachedToDevice,
    "profile_buttons": controller.physicalInputProfile.buttons.keys.sorted(),
    "profile_axes": controller.physicalInputProfile.axes.keys.sorted(),
    "profile_dpads": controller.physicalInputProfile.dpads.keys.sorted(),
    "has_haptics": controller.haptics != nil,
    "haptic_localities": controller.haptics.map { $0.supportedLocalities.map { $0.rawValue }.sorted() } ?? [],
    "has_light": controller.light != nil,
]
if let battery = controller.battery {
    identity["battery_level"] = battery.batteryLevel
    identity["battery_state"] = ["unknown", "discharging", "charging", "full"][min(3, max(0, battery.batteryState.rawValue + 1))]
} else {
    identity["battery_level"] = NSNull()
}
report["identity"] = identity
say("Found: \(controller.vendorName ?? "unnamed") (category \"\(controller.productCategory)\", \(identity["extended_gamepad_class"] ?? "no extended gamepad"))")

guard let pad else {
    say("This controller has no extended gamepad profile; only the identity was recorded.")
    report["note"] = "no extended gamepad"
    writeReport()
    exit(0)
}

// MARK: - Resting drift

say("\nHands off the controller for 3 seconds (measuring resting drift)...")
var rest: [String: Double] = ["lx": 0, "ly": 0, "rx": 0, "ry": 0, "lt": 0, "rt": 0]
var restSamples = 0
let restEnd = Date().addingTimeInterval(virtualMode ? 0.2 : 3)
while Date() < restEnd {
    pump(0.01)
    restSamples += 1
    let values: [String: Float] = [
        "lx": pad.leftThumbstick.xAxis.value, "ly": pad.leftThumbstick.yAxis.value,
        "rx": pad.rightThumbstick.xAxis.value, "ry": pad.rightThumbstick.yAxis.value,
        "lt": pad.leftTrigger.value, "rt": pad.rightTrigger.value,
    ]
    for (key, value) in values { rest[key] = max(rest[key] ?? 0, Double(abs(value))) }
}
report["resting_max_abs"] = rest
report["resting_samples"] = restSamples

// MARK: - Guided presses

struct Prompt {
    let label: String
    let expected: String
    let optional: Bool
}

var prompts: [Prompt] = [
    Prompt(label: "A (bottom face button)", expected: "south", optional: false),
    Prompt(label: "B (right face button)", expected: "east", optional: false),
    Prompt(label: "X (left face button)", expected: "west", optional: false),
    Prompt(label: "Y (top face button)", expected: "north", optional: false),
    Prompt(label: "LB (left bumper)", expected: "left-shoulder", optional: false),
    Prompt(label: "RB (right bumper)", expected: "right-shoulder", optional: false),
    Prompt(label: "LT (left trigger, fully)", expected: "left-trigger", optional: false),
    Prompt(label: "RT (right trigger, fully)", expected: "right-trigger", optional: false),
    Prompt(label: "left stick click (press the stick in)", expected: "left-stick", optional: false),
    Prompt(label: "right stick click", expected: "right-stick", optional: false),
    Prompt(label: "Menu (three lines, right of centre)", expected: "menu", optional: false),
    Prompt(label: "View (two squares, left of centre)", expected: "view", optional: false),
    Prompt(label: "D-pad up", expected: "dpad-up", optional: false),
    Prompt(label: "D-pad down", expected: "dpad-down", optional: false),
    Prompt(label: "D-pad left", expected: "dpad-left", optional: false),
    Prompt(label: "D-pad right", expected: "dpad-right", optional: false),
    Prompt(label: "Share (centre button below the Xbox button, Series controllers only)", expected: "share", optional: true),
    Prompt(label: "Xbox button (macOS may take it for itself)", expected: "home", optional: true),
]
if xbox?.paddleButton1 != nil {
    for index in 1...4 {
        prompts.append(Prompt(label: "back paddle P\(index)", expected: "paddle\(index)", optional: true))
    }
}

/// Virtual mode presses the expected button itself so the logic can be checked.
func simulatePress(_ expected: String, _ down: Bool) {
    let value: Float = down ? 1 : 0
    switch expected {
    case "south": pad.buttonA.setValue(value)
    case "east": pad.buttonB.setValue(value)
    case "west": pad.buttonX.setValue(value)
    case "north": pad.buttonY.setValue(value)
    case "left-shoulder": pad.leftShoulder.setValue(value)
    case "right-shoulder": pad.rightShoulder.setValue(value)
    case "left-trigger": pad.leftTrigger.setValue(value)
    case "right-trigger": pad.rightTrigger.setValue(value)
    case "left-stick": pad.leftThumbstickButton?.setValue(value)
    case "right-stick": pad.rightThumbstickButton?.setValue(value)
    case "menu": pad.buttonMenu.setValue(value)
    case "view": pad.buttonOptions?.setValue(value)
    case "dpad-up": pad.dpad.setValueForXAxis(0, yAxis: value)
    case "dpad-down": pad.dpad.setValueForXAxis(0, yAxis: -value)
    case "dpad-left": pad.dpad.setValueForXAxis(-value, yAxis: 0)
    case "dpad-right": pad.dpad.setValueForXAxis(value, yAxis: 0)
    default: break
    }
}

say("\nButton check: press and release each button when asked. Do nothing to skip (\(Int(promptSeconds)) s each).")
var pressResults: [[String: Any]] = []
for prompt in prompts {
    say("  Press \(prompt.label)")
    if virtualMode { simulatePress(prompt.expected, true) }
    var seen = Set<String>()
    var seenProfile = Set<String>()
    let answered = wait(upTo: promptSeconds) {
        let now = pressedElements(pad)
        seen.formUnion(now)
        seenProfile.formUnion(pressedProfileElements(controller))
        return !now.isEmpty
    }
    if virtualMode { simulatePress(prompt.expected, false) }
    // Wait for release so one press is not counted for the next prompt.
    _ = wait(upTo: promptSeconds) { pressedElements(pad).isEmpty }
    let outcome: String
    if !answered {
        outcome = "no input"
    } else if seen == [prompt.expected] {
        outcome = "match"
    } else if seen.contains(prompt.expected) {
        outcome = "match with extra elements"
    } else {
        outcome = "different element"
    }
    say("    -> \(outcome)\(answered ? ": " + seen.sorted().joined(separator: ", ") : "")")
    pressResults.append([
        "prompt": prompt.label,
        "expected": prompt.expected,
        "optional": prompt.optional,
        "outcome": outcome,
        "elements": seen.sorted(),
        "profile_elements": seenProfile.sorted(),
    ])
}
report["presses"] = pressResults

// MARK: - Stick ranges

func measureStick(_ name: String, _ stick: GCControllerDirectionPad) -> [String: Any] {
    say("\nRotate the \(name) stick slowly around its full edge for 5 seconds, then let go.")
    var maxX = 0.0, minX = 0.0, maxY = 0.0, minY = 0.0, maxMagnitude = 0.0, maxDiagonal = 0.0
    var samples = 0
    var distinct = Set<Float>()
    let end = Date().addingTimeInterval(virtualMode ? 0.3 : 5)
    var angle = 0.0
    while Date() < end {
        if virtualMode {
            angle += 0.2
            stick.setValueForXAxis(Float(cos(angle)), yAxis: Float(sin(angle)))
        }
        pump(0.005)
        let x = Double(stick.xAxis.value), y = Double(stick.yAxis.value)
        samples += 1
        distinct.insert(stick.xAxis.value)
        maxX = max(maxX, x); minX = min(minX, x); maxY = max(maxY, y); minY = min(minY, y)
        let magnitude = (x * x + y * y).squareRoot()
        maxMagnitude = max(maxMagnitude, magnitude)
        // Near a 45-degree diagonal: both axes within 20 % of each other.
        if abs(x) > 0.3, abs(y) > 0.3, abs(abs(x) - abs(y)) < 0.2 * max(abs(x), abs(y)) {
            maxDiagonal = max(maxDiagonal, magnitude)
        }
    }
    if virtualMode { stick.setValueForXAxis(0, yAxis: 0) }
    pump(virtualMode ? 0.05 : 0.5)
    let released = (Double(stick.xAxis.value), Double(stick.yAxis.value))
    say("    x \(String(format: "%.3f", minX))...\(String(format: "%.3f", maxX)), y \(String(format: "%.3f", minY))...\(String(format: "%.3f", maxY)), largest length \(String(format: "%.3f", maxMagnitude)), largest diagonal length \(String(format: "%.3f", maxDiagonal))")
    return [
        "min_x": minX, "max_x": maxX, "min_y": minY, "max_y": maxY,
        "max_length": maxMagnitude, "max_diagonal_length": maxDiagonal,
        "samples": samples, "distinct_x_values": distinct.count,
        "after_release": [released.0, released.1],
    ]
}

func measureTrigger(_ name: String, _ trigger: GCControllerButtonInput) -> [String: Any] {
    say("\nSqueeze the \(name) trigger slowly all the way in, then release, over about 4 seconds.")
    var maxValue = 0.0
    var distinct = Set<Float>()
    var pressedAt: Double?
    let end = Date().addingTimeInterval(virtualMode ? 0.3 : 4)
    var step: Float = 0
    while Date() < end {
        if virtualMode {
            step = min(1, step + 0.05)
            trigger.setValue(step)
        }
        pump(0.005)
        let value = Double(trigger.value)
        distinct.insert(trigger.value)
        maxValue = max(maxValue, value)
        if trigger.isPressed, pressedAt == nil { pressedAt = value }
    }
    if virtualMode { trigger.setValue(0) }
    say("    max \(String(format: "%.3f", maxValue)), \(distinct.count) distinct values, reports pressed from \(pressedAt.map { String(format: "%.3f", $0) } ?? "never")")
    return [
        "max": maxValue, "distinct_values": distinct.count,
        "pressed_threshold": pressedAt ?? NSNull(), "analog": trigger.isAnalog,
    ]
}

if !quickMode {
    report["left_stick"] = measureStick("left", pad.leftThumbstick)
    report["right_stick"] = measureStick("right", pad.rightThumbstick)
    report["left_trigger"] = measureTrigger("left", pad.leftTrigger)
    report["right_trigger"] = measureTrigger("right", pad.rightTrigger)
}

// MARK: - Rumble

func rumble(_ locality: GCHapticsLocality) -> [String: Any] {
    guard let haptics = controller.haptics else { return ["result": "no haptics"] }
    guard let engine = haptics.createEngine(withLocality: locality) else {
        return ["result": "engine not created"]
    }
    do {
        try engine.start()
        let event = CHHapticEvent(
            eventType: .hapticContinuous,
            parameters: [CHHapticEventParameter(parameterID: .hapticIntensity, value: 1)],
            relativeTime: 0, duration: 0.6
        )
        let player = try engine.makePlayer(with: CHHapticPattern(events: [event], parameters: []))
        try player.start(atTime: CHHapticTimeImmediate)
        pump(0.9)
        engine.stop()
        return ["result": "played"]
    } catch {
        return ["result": "error", "error": error.localizedDescription]
    }
}

if !quickMode && !noHaptics {
    var rumbleResults: [String: Any] = [:]
    let supported = controller.haptics?.supportedLocalities ?? []
    for locality in [GCHapticsLocality.leftHandle, .rightHandle, .handles, .default] where supported.contains(locality) {
        say("\nRumble test: \(locality.rawValue) for 0.6 seconds...")
        var outcome = rumble(locality)
        if (outcome["result"] as? String) == "played" {
            outcome["felt"] = askYesNo("Did you feel it, and on the expected side?")
        }
        rumbleResults[locality.rawValue] = outcome
    }
    report["rumble"] = rumbleResults
}

report["comments"] = virtualMode ? "" : {
    say("\nAny comment (stick drift, sticky buttons, wired or Bluetooth)? Enter to finish:")
    return readLine() ?? ""
}()

// MARK: - Report

func writeReport() {
    let stamp = ISO8601DateFormatter().string(from: Date()).replacingOccurrences(of: ":", with: "-")
    let path = FileManager.default.currentDirectoryPath + "/controller-report-\(stamp).json"
    do {
        let data = try JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted, .sortedKeys])
        try data.write(to: URL(fileURLWithPath: path))
        say("\nReport written to \(path)")
        say("Please send that file back. It contains no serial number or account data.")
    } catch {
        say("Could not write the report: \(error.localizedDescription)")
        exit(1)
    }
}

let answeredRequired = pressResults.filter { !($0["optional"] as? Bool ?? false) }
let matches = answeredRequired.filter { ($0["outcome"] as? String) == "match" }.count
say("\nSummary: \(matches) of \(answeredRequired.count) required buttons matched their expected element.")
writeReport()
