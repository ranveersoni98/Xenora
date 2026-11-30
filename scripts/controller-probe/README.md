# Xenora controller probe

This tool records what macOS's GameController framework reports for one physical controller. Xenora uses the report to check its controller profiles against real hardware. The probe only reads the controller. It changes nothing on the Mac and needs no Xenora checkout.

## What you need

- An Apple Silicon Mac running macOS 14 or later.
- The Xcode Command Line Tools. `swift --version` should print a version; if it doesn't, run `xcode-select --install`.
- The controller, connected by USB or paired in System Settings > Bluetooth.

## Run it (about 3 minutes)

```sh
swift controller-probe.swift
```

It walks you through four steps:

1. **Hands off (3 seconds).** This measures stick drift at rest.
2. **Buttons.** Press and release each button when asked. If a button doesn't exist or nothing happens, wait 8 seconds and the probe moves on.
3. **Sticks and triggers.** Rotate each stick around its full edge, then squeeze each trigger slowly all the way in.
4. **Rumble.** Each motor plays for under a second. Answer `y` or `n` to say whether you felt it on the expected side.

Options:

- `--quick` skips sticks, triggers and rumble.
- `--no-haptics` skips only the rumble step.

If the Terminal asks to allow access to the controller or to input monitoring, allow it; the probe reads only the controller.

## Send back

The probe writes `controller-report-<date>.json` in the folder you ran it from. Send that file back, and mention:

- the exact controller model, for example "Xbox Wireless Controller, Series X|S" or "Xbox One controller, model 1708";
- whether it was connected by USB or Bluetooth.

The report contains the controller's name and category, the button names, measured ranges and your answers. It contains no serial number, account or other personal data.

If you have time, a second run on the other connection (USB or Bluetooth) is useful.
