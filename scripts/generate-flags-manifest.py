#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate the CLI flag and environment manifest the Xenora app renders.

``xenora run`` parses its arguments by hand in ``crates/cli/src/runner.rs``, so
there is no clap table to introspect. This script keeps one curated source of
truth (the tables below) and verifies it against the Rust sources:

* every ``--flag`` the run parser accepts must be declared here;
* every ``XENORA_*`` variable the CLI reads must be declared here or listed in
  ``INTERNAL_ENV`` with a reason;
* every declared flag or variable must still exist in the sources (so stale
  entries fail too).

Usage:
  scripts/generate-flags-manifest.py           # rewrite the manifest
  scripts/generate-flags-manifest.py --check   # fail when it is stale

The app reads ``app/Sources/Xenora/Resources/cli-flags.json``; see
``CLIFlagManifest.swift``.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST_RELATIVE = Path("app/Sources/Xenora/Resources/cli-flags.json")
RUNNER_RELATIVE = Path("crates/cli/src/runner.rs")
CLI_SOURCE_RELATIVE = Path("crates/cli/src")
RUNTIME_ENV_ROOTS = (
    Path("crates/loader/src"),
    Path("crates/metal/src"),
    Path("crates/streaming/src"),
    Path("crates/audio/src"),
    Path("crates/ffi/src"),
)

FLAG_PATTERN = re.compile(r'Some\("(--[a-z0-9][a-z0-9-]*)"\)')
ENV_PATTERN = re.compile(r"\bXENORA_[A-Z0-9_]+\b")

GROUPS = [
    {
        "id": "launch",
        "title": "Launch",
        "symbol": "play.fill",
        "summary": "What runs and how its identity is pinned.",
    },
    {
        "id": "modules",
        "title": "Modules & packages",
        "symbol": "shippingbox",
        "summary": "Companion DLLs, provisioned runtime images and COM servers.",
    },
    {
        "id": "graphics",
        "title": "Graphics",
        "symbol": "display",
        "summary": "Presentation, scaling and MetalFX stages.",
    },
    {
        "id": "audio",
        "title": "Audio",
        "symbol": "speaker.wave.2",
        "summary": "Guest audio output and mixer interpolation.",
    },
    {
        "id": "input",
        "title": "Input",
        "symbol": "gamecontroller",
        "summary": "Controller modes, scripted keys and the menu gate.",
    },
    {
        "id": "threads",
        "title": "Threads",
        "symbol": "cpu",
        "summary": "Guest-thread execution model and translation caches.",
    },
    {
        "id": "limits",
        "title": "Limits",
        "symbol": "hourglass",
        "summary": "Step, wall-clock and memory budgets.",
    },
    {
        "id": "diagnostics",
        "title": "Diagnostics",
        "symbol": "stethoscope",
        "summary": "Tracing, capture and archive output.",
    },
]


def choices(*values: str) -> list[dict[str, str]]:
    return [
        {"value": value, "title": value.replace("-", " ").capitalize()}
        for value in values
    ]


def named_choices(*pairs: tuple[str, str]) -> list[dict[str, str]]:
    return [{"value": value, "title": title} for value, title in pairs]


def value_spec(
    kind: str,
    *,
    arity: int | None = None,
    placeholder: str | None = None,
    fields: tuple[str, ...] = (),
    options: list[dict[str, str]] | None = None,
    minimum: int | None = None,
    maximum: int | None = None,
    optional: bool = False,
    on_value: str | None = None,
    off_value: str | None = None,
    default_on: bool = False,
) -> dict:
    if kind == "switch":
        arity = 0
    elif arity is None:
        arity = 2 if kind == "pair" else 1
    return {
        "kind": kind,
        "arity": arity,
        "placeholder": placeholder,
        "fields": list(fields),
        "choices": options or [],
        "minimum": minimum,
        "maximum": maximum,
        "optional": optional,
        "onValue": on_value,
        "offValue": off_value,
        "defaultOn": default_on,
    }


def flag(
    name: str,
    group: str,
    surface: str,
    summary: str,
    *,
    help: str | None = None,
    kind: str = "switch",
    placeholder: str | None = None,
    fields: tuple[str, ...] = (),
    options: list[dict[str, str]] | None = None,
    minimum: int | None = None,
    maximum: int | None = None,
    optional_value: bool = False,
    repeatable: bool = False,
    required: bool = False,
    default: str | None = None,
    excludes: tuple[str, ...] = (),
    requires: tuple[str, ...] = (),
) -> dict:
    return {
        "id": "run." + name.removeprefix("--"),
        "command": "run",
        "flag": name,
        "env": None,
        "group": group,
        "surface": surface,
        "summary": summary,
        "help": help or summary,
        "repeatable": repeatable,
        "required": required,
        "default": default,
        "value": value_spec(
            kind,
            placeholder=placeholder,
            fields=fields,
            options=options,
            minimum=minimum,
            maximum=maximum,
            optional=optional_value,
        ),
        "excludes": list(excludes),
        "requires": list(requires),
    }


def environment(
    name: str,
    group: str,
    surface: str,
    summary: str,
    *,
    help: str | None = None,
    kind: str = "switch",
    placeholder: str | None = None,
    options: list[dict[str, str]] | None = None,
    minimum: int | None = None,
    maximum: int | None = None,
    default: str | None = None,
    on_value: str | None = "1",
    off_value: str | None = None,
    default_on: bool = False,
) -> dict:
    return {
        "id": "env." + name,
        "command": "run",
        "flag": None,
        "env": name,
        "group": group,
        "surface": surface,
        "summary": summary,
        "help": help or summary,
        "repeatable": False,
        "required": False,
        "default": default,
        "value": value_spec(
            kind,
            placeholder=placeholder,
            options=options,
            minimum=minimum,
            maximum=maximum,
            on_value=on_value,
            off_value=off_value,
            default_on=default_on,
        ),
        "excludes": [],
        "requires": [],
    }


# The run command's surface, in the order the parser accepts it. ``surface``
# tells the app where an option belongs:
#   dedicated - a hand-written editor already exists in the app;
#   advanced  - rendered generically from this manifest;
#   hidden    - internal to the supervisor/worker or unusable for hosted runs.
RUN_OPTIONS = [
    flag(
        "--experimental",
        "launch",
        "hidden",
        "Required marker for the experimental run command.",
        help="The app always supplies it.",
    ),
    flag(
        "--pe",
        "launch",
        "dedicated",
        "The executable to run.",
        kind="path",
        placeholder="path",
        required=True,
        help="Chosen with Open Executable… or dragged onto the window.",
    ),
    flag(
        "--sha256",
        "launch",
        "dedicated",
        "Run only when the executable has this SHA-256.",
        kind="hex64",
        placeholder="64 hex digits",
    ),
    flag(
        "--package",
        "modules",
        "dedicated",
        "A companion module loaded beside the entry executable.",
        kind="path",
        placeholder="module path",
        repeatable=True,
        help="The app's companion DLL editor supplies it.",
    ),
    flag(
        "--module",
        "modules",
        "dedicated",
        "Admit a module snapshot to the closed-world store.",
        kind="pair",
        fields=("name", "path"),
        placeholder="name=path",
        repeatable=True,
    ),
    flag(
        "--system-fixture",
        "modules",
        "dedicated",
        "Admit a module as an authored system fixture.",
        kind="pair",
        fields=("name", "path"),
        placeholder="name=path",
        repeatable=True,
    ),
    flag(
        "--runtime-image",
        "modules",
        "dedicated",
        "Admit a provisioned runtime image.",
        kind="pair",
        fields=("name", "path"),
        placeholder="name=path",
        repeatable=True,
    ),
    flag(
        "--microsoft-game-config",
        "modules",
        "dedicated",
        "MicrosoftGame.config for package identity.",
        kind="path",
        placeholder="MicrosoftGame.config",
    ),
    flag(
        "--fixture-data",
        "modules",
        "dedicated",
        "A root data file for an authored fixture runtime.",
        kind="pair",
        fields=("name", "path"),
        placeholder="name=path",
        repeatable=True,
    ),
    flag(
        "--com-inproc",
        "modules",
        "dedicated",
        "An in-process COM server (CLSID and logical DLL).",
        kind="pair",
        fields=("CLSID", "module.dll"),
        placeholder="CLSID=module.dll",
        repeatable=True,
    ),
    flag(
        "--gdk-runtime",
        "modules",
        "dedicated",
        "Gaming runtime backend.",
        kind="enum",
        options=choices("none", "synthetic", "image"),
        placeholder="none|synthetic|image",
    ),
    flag(
        "--runtime-fixture",
        "modules",
        "dedicated",
        "Authored runtime fixture services.",
        kind="enum",
        options=choices("none", "diagnostics"),
        placeholder="none|diagnostics",
    ),
    flag(
        "--private-runtime-exports",
        "modules",
        "dedicated",
        "Serve private runtime exports (requires the synthetic runtime).",
    ),
    flag(
        "--refuse-private-runtime-exports",
        "modules",
        "dedicated",
        "Refuse private runtime exports (requires the synthetic runtime).",
    ),
    flag(
        "--env",
        "launch",
        "dedicated",
        "A guest environment variable.",
        kind="pair",
        fields=("name", "value"),
        placeholder="name=value",
        repeatable=True,
        help="The app's guest environment editor supplies it.",
    ),
    flag(
        "--graphics-backend",
        "graphics",
        "dedicated",
        "Guest graphics backend.",
        kind="enum",
        options=choices("reference", "metal"),
        placeholder="reference|metal",
    ),
    flag(
        "--present-window",
        "graphics",
        "dedicated",
        "Present guest frames in a window.",
        requires=("run.graphics-backend",),
    ),
    flag(
        "--resolution",
        "graphics",
        "dedicated",
        "Presentation resolution preset.",
        kind="enum",
        options=choices("1080p", "1440p"),
        placeholder="1080p|1440p",
        excludes=("run.width", "run.height"),
    ),
    flag(
        "--width",
        "graphics",
        "dedicated",
        "Presentation width in pixels.",
        kind="integer",
        minimum=1,
        maximum=4096,
        placeholder="1...4096",
        requires=("run.height",),
    ),
    flag(
        "--height",
        "graphics",
        "dedicated",
        "Presentation height in pixels.",
        kind="integer",
        minimum=1,
        maximum=4096,
        placeholder="1...4096",
        requires=("run.width",),
    ),
    flag(
        "--fullscreen",
        "graphics",
        "dedicated",
        "Present fullscreen.",
        requires=("run.present-window",),
    ),
    flag(
        "--metalfx",
        "graphics",
        "advanced",
        "MetalFX stage for presented frames.",
        kind="enum",
        options=choices("spatial", "temporal", "interpolation", "off"),
        placeholder="spatial|temporal|interpolation|off",
        optional_value=True,
        default="off",
        excludes=("run.metalfx-temporal", "run.pixels"),
        requires=("run.present-window",),
        help="A bare --metalfx means spatial. Requires --present-window.",
    ),
    flag(
        "--metalfx-temporal",
        "graphics",
        "advanced",
        "Force MetalFX temporal upscaling.",
        excludes=("run.metalfx", "run.pixels"),
        requires=("run.present-window",),
    ),
    flag(
        "--pixels",
        "graphics",
        "advanced",
        "Present raw guest pixels without compositing.",
        excludes=("run.present-window", "run.metalfx", "run.metalfx-temporal"),
        requires=("run.graphics-backend",),
    ),
    flag(
        "--controller",
        "input",
        "advanced",
        "Controller handling for presented runs.",
        kind="enum",
        options=choices("auto", "off", "gamepad", "keyboard"),
        placeholder="auto|off|gamepad|keyboard",
        optional_value=True,
        default="off",
        requires=("run.present-window",),
        help="A bare --controller means auto. Requires --present-window.",
    ),
    flag(
        "--max-steps",
        "limits",
        "dedicated",
        "Instruction limit for the run.",
        kind="unsigned",
        minimum=1,
        placeholder="unbounded",
    ),
    flag(
        "--wall-seconds",
        "limits",
        "dedicated",
        "Wall deadline in seconds.",
        kind="unsigned",
        minimum=1,
        maximum=3600,
        placeholder="1...3600",
        default="15",
        excludes=("run.no-wall-limit",),
    ),
    flag(
        "--no-wall-limit",
        "limits",
        "advanced",
        "Disable the program's wall deadline.",
        excludes=("run.wall-seconds",),
    ),
    flag(
        "--max-executable-bytes",
        "limits",
        "dedicated",
        "Maximum executable image bytes.",
        kind="unsigned",
        minimum=1,
        placeholder="1073741824",
        default="1073741824",
    ),
    flag(
        "--max-mapped-image-bytes",
        "limits",
        "dedicated",
        "Maximum mapped image bytes.",
        kind="unsigned",
        minimum=1,
        placeholder="CLI default",
    ),
    flag(
        "--export-guest-file",
        "diagnostics",
        "dedicated",
        "Copy a guest file to the host after the run.",
        kind="pair",
        fields=("guest path", "host path"),
        placeholder="guest-path host-path",
    ),
    flag(
        "--trace",
        "diagnostics",
        "dedicated",
        "Trace startup stages to standard error.",
    ),
    flag(
        "--startup-report",
        "diagnostics",
        "hidden",
        "Emit the supervisor startup report.",
        help="The app enables it for the bundled worker.",
    ),
    flag(
        "--startup-report-worker",
        "diagnostics",
        "hidden",
        "Worker side of the startup report.",
        kind="integer",
        placeholder="descriptor",
    ),
    flag(
        "--guest-file-export-worker",
        "diagnostics",
        "hidden",
        "Worker side of the guest file export.",
        kind="pair",
        fields=("guest path", "descriptor"),
        placeholder="guest-path descriptor",
    ),
    flag(
        "--metal-hud",
        "diagnostics",
        "hidden",
        "Metal HUD for embedded fixtures.",
        help="Rejected for hosted program runs, which have no draw path.",
    ),
    flag(
        "--worker",
        "launch",
        "hidden",
        "Run as the supervisor's worker process.",
    ),
    flag(
        "--program",
        "launch",
        "hidden",
        "Worker: treat the file as a program, not a fixture.",
    ),
]

ENV_OPTIONS = [
    environment(
        "XENORA_AUDIO_OUTPUT",
        "audio",
        "dedicated",
        "Guest audio output backend.",
        kind="enum",
        options=choices("coreaudio", "offline"),
        placeholder="coreaudio|offline",
        help="Set in Settings › General › Audio; unset prefers Core Audio.",
    ),
    environment(
        "XENORA_AUDIO_INTERPOLATION",
        "audio",
        "dedicated",
        "Mixer source-voice interpolation.",
        kind="enum",
        options=choices("linear", "cubic"),
        placeholder="linear|cubic",
        help="Set in Settings › General › Audio; unset means linear.",
    ),
    environment(
        "XENORA_THREADS",
        "threads",
        "settings",
        "Guest-thread execution model.",
        kind="enum",
        options=choices("host", "concurrent"),
        placeholder="host|concurrent",
        help="Unset keeps the default deterministic scheduler. host parks guest slices on host workers; concurrent gives each guest thread its own DBT engine.",
    ),
    environment(
        "XENORA_JIT_CACHE_MIB",
        "threads",
        "settings",
        "Hosted JIT translation cache cap in MiB.",
        kind="integer",
        minimum=1,
        placeholder="MiB",
        help="The runtime caps it by memory profile; the automatic profile accepts 1–256 MiB. Unset uses the profile's capacity.",
    ),
    environment(
        "XENORA_DBT_CACHE_DIR",
        "threads",
        "settings",
        "On-disk translation cache directory.",
        kind="path",
        placeholder="directory",
        help="Unset disables the persistent cache. Restored blocks are verified before use.",
    ),
    environment(
        "XENORA_HOST_QOS",
        "threads",
        "settings",
        "Host QoS promotion for runtime threads.",
        kind="switch",
        on_value=None,
        off_value="0",
        default_on=True,
        help="Set to 0 to opt out of QoS promotion.",
    ),
    environment(
        "XENORA_QUANTUM",
        "threads",
        "settings",
        "Instructions per scheduler quantum.",
        kind="integer",
        minimum=1,
        placeholder="instructions",
        help="Diagnostic override for interleaving A/B tests.",
    ),
    environment(
        "XENORA_SETTLE_PARK",
        "threads",
        "settings",
        "Generation-counted futex parking.",
        kind="enum",
        options=named_choices(("0", "Disabled")),
        default="enabled",
        help="Parking is on unless this is set to 0.",
    ),
    environment(
        "XENORA_CONTROLLER",
        "input",
        "settings",
        "Controller mode when no --controller flag is given.",
        kind="enum",
        options=choices("auto", "off", "gamepad", "keyboard"),
        placeholder="auto|off|gamepad|keyboard",
        default="off",
    ),
    environment(
        "XENORA_KEYS_FILE",
        "input",
        "settings",
        "Scheduled key-press file for scripted input.",
        kind="path",
        placeholder="path",
    ),
    environment(
        "XENORA_KEYMAP",
        "input",
        "advanced",
        "Keymap file for the controller-input layer.",
        kind="path",
        placeholder="path",
    ),
    environment(
        "XENORA_KEYS",
        "input",
        "advanced",
        "Inline scheduled key presses.",
        kind="string",
        placeholder="<seconds>:<Key>, ...",
    ),
    environment(
        "XENORA_KEYBOARD_STANDIN",
        "input",
        "settings",
        "Keyboard stand-in echo for pad input.",
        kind="switch",
        on_value="1",
        off_value="0",
        default_on=True,
        help="Set to 0 to present a gamepad only (Xbox-only presentation).",
    ),
    environment(
        "XENORA_MENU_GATE_DRAWS",
        "input",
        "settings",
        "Draw threshold for menu-gate detection.",
        kind="integer",
        minimum=0,
        placeholder="draws",
    ),
    environment(
        "XENORA_MENU_GATE_WINDOW_MS",
        "input",
        "settings",
        "Stop window after menu-gate detection.",
        kind="integer",
        minimum=0,
        placeholder="milliseconds",
    ),
    environment(
        "XENORA_MENU_GATE_BUTTONS",
        "input",
        "advanced",
        "Menu-gate button sequence.",
        kind="string",
        placeholder="A,Start",
    ),
    environment(
        "XENORA_SYNTH_START_PRESS",
        "input",
        "settings",
        "Synthetic start-button press supercycle.",
        kind="switch",
        on_value="1",
        help="Any value other than 1 is off.",
    ),
    environment(
        "XENORA_INPUT_HOLD_WARMUP",
        "input",
        "advanced",
        "Hold warm-up before input is published.",
        kind="string",
        placeholder="value",
    ),
    environment(
        "XENORA_RENDER_SCALE",
        "graphics",
        "settings",
        "Guest presentation render scale.",
        kind="string",
        placeholder="1.0",
    ),
    environment(
        "XENORA_PRESENT_FRAMES_IN_FLIGHT",
        "graphics",
        "settings",
        "Present frames queued in flight.",
        kind="integer",
        minimum=1,
        placeholder="frames",
    ),
    environment(
        "XENORA_PRESENT_30HZ_PACING",
        "graphics",
        "settings",
        "Cap presentation pacing at 30 Hz.",
    ),
    environment(
        "XENORA_PRESENT_SHA256",
        "graphics",
        "settings",
        "Per-present frame SHA-256 evidence.",
        kind="enum",
        options=named_choices(("0", "Disabled")),
        default="enabled",
        help="Only an exact 0 disables it; unset keeps it on.",
    ),
    environment(
        "XENORA_DISPLAY_LINK",
        "graphics",
        "settings",
        "Use a display link for presentation timing.",
    ),
    environment(
        "XENORA_DISPLAY_LINK_FRAME_LATENCY",
        "graphics",
        "advanced",
        "Requested display-link frame latency.",
        kind="integer",
        minimum=1,
        placeholder="frames",
    ),
    environment(
        "XENORA_PRESENT_SEAM",
        "graphics",
        "advanced",
        "Presentation seam option.",
        kind="string",
        placeholder="value",
    ),
    environment(
        "XENORA_PRESENT_RESOLVE_TEXTURE",
        "graphics",
        "advanced",
        "Resolve texture presentation option.",
        kind="string",
        placeholder="value",
    ),
    environment(
        "XENORA_TEXTURE_CACHE",
        "graphics",
        "advanced",
        "Texture cache sizing.",
        kind="string",
        placeholder="value",
    ),
    environment(
        "XENORA_RETAINED_QUEUE",
        "graphics",
        "advanced",
        "Retained presentation queue option.",
        kind="string",
        placeholder="value",
    ),
    environment(
        "XENORA_METAL_HUD",
        "graphics",
        "dedicated",
        "Metal HUD for runtime draws.",
        help="The app's Display toggle sets the HUD itself.",
    ),
    environment(
        "XENORA_METALFX",
        "graphics",
        "hidden",
        "MetalFX stage default.",
        kind="enum",
        options=choices("spatial", "temporal", "interpolation", "off"),
        placeholder="spatial|temporal|interpolation|off",
        help="Prefer the per-run Advanced › MetalFX control.",
    ),
    environment(
        "XENORA_GUEST_FRAME_RATE_HZ",
        "graphics",
        "settings",
        "Guest frame-rate hint in Hz.",
        kind="integer",
        minimum=1,
        placeholder="60",
    ),
    environment(
        "XENORA_NO_AUTO_PACKAGE",
        "modules",
        "advanced",
        "Disable automatic package detection.",
    ),
    environment(
        "XENORA_GRAPHICS_TRACE",
        "diagnostics",
        "settings",
        "Trace the graphics path.",
    ),
    environment(
        "XENORA_EVENT_TRACE",
        "diagnostics",
        "settings",
        "Event trace output.",
        kind="string",
        placeholder="path or 1",
    ),
    environment(
        "XENORA_DUMP_PRESENT_FRAMES",
        "diagnostics",
        "settings",
        "Directory for captured present frames.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_HOST_FRAME_CAPTURE_DIR",
        "diagnostics",
        "settings",
        "Directory for host frame captures.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_PHOENIX_FIXTURE_DIR",
        "diagnostics",
        "settings",
        "Phoenix fixture directory.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_FRAME_PREWARM",
        "diagnostics",
        "advanced",
        "Frame prewarm count.",
        kind="integer",
        minimum=0,
        placeholder="frames",
    ),
    environment(
        "XENORA_ACTIVATE_WINDOW",
        "diagnostics",
        "settings",
        "Activate the presentation window.",
    ),
    environment(
        "XENORA_IGNORE_OCCLUSION",
        "diagnostics",
        "settings",
        "Keep presenting while the window is occluded.",
    ),
    environment(
        "XENORA_XAUDIO2_LOG",
        "diagnostics",
        "settings",
        "Log XAudio2 calls.",
    ),
    environment(
        "XENORA_SAVE_ROOT",
        "diagnostics",
        "settings",
        "Host root for offline save namespaces.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_PROFILE_ROOT",
        "diagnostics",
        "settings",
        "Host root for offline profile namespaces.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_BINARY_ARCHIVE",
        "diagnostics",
        "advanced",
        "Binary archive output path.",
        kind="path",
        placeholder="path",
    ),
    environment(
        "XENORA_BINARY_ARCHIVE_DIR",
        "diagnostics",
        "advanced",
        "Binary archive directory.",
        kind="path",
        placeholder="directory",
    ),
    environment(
        "XENORA_BINARY_ARCHIVE_AUTOSAVE",
        "diagnostics",
        "advanced",
        "Automatically save binary archives.",
    ),
    environment(
        "XENORA_BINARY_ARCHIVE_STRICT",
        "diagnostics",
        "advanced",
        "Fail on binary archive errors.",
    ),
]

# Variables the CLI reads for internals, tests or build metadata. They are not
# app configuration; classifying them here keeps the drift check strict: a new
# variable fails until it is either declared above or listed here.
INTERNAL_ENV = {
    "XENORA_APP_ICON": "Finder/icon override used by the window presenter.",
    "XENORA_ASSET_SNAPSHOT": "Asset snapshot tracing.",
    "XENORA_ASSET_SNAPSHOT_EXTRA": "Asset snapshot tracing.",
    "XENORA_ASSET_STREAM_ROOT": "Asset streaming root used by fixtures.",
    "XENORA_BUILD_DIRTY": "Build metadata written by crates/cli/build.rs.",
    "XENORA_BUILD_REVISION": "Build metadata written by crates/cli/build.rs.",
    "XENORA_CONSOLE": "Console profile override read by the userdata CLI.",
    "XENORA_GAME_NAME": "Per-game directory name override for the userdata CLI.",
    "XENORA_GUEST_DRIVE_ROOT": "Guest drive root override for the userdata CLI.",
    "XENORA_LOCAL_PROFILE": "Local Xbox profile override for the userdata CLI.",
    "XENORA_USERDATA_ROOT": "User data root override for the userdata CLI.",
    "XENORA_DBT_FALLBACK_HIST": "DBT fallback histogram debugging.",
    "XENORA_DUMP_SAMPLED_TEXTURE": "Sampled-texture dump debugging.",
    "XENORA_EXPERIMENTAL_TELEMETRY_REFERENCE": "Experimental telemetry reference path.",
    "XENORA_PHOENIX_V36_8_SAMPLERS": "Phoenix sampler experiment.",
    "XENORA_SLOT86_TRACE": "Phoenix slot-86 trace.",
    "XENORA_TEST_INHERITED_REPORT_FD": "Test-only inherited report descriptor.",
    "XENORA_VERSION": "Version string compiled into the CLI.",
}


def _option_ids(option: dict) -> set[str]:
    ids = {option["id"]}
    ids.update(option["excludes"])
    ids.update(option["requires"])
    return ids


def build_manifest() -> dict:
    options = RUN_OPTIONS + ENV_OPTIONS
    return {
        "schemaVersion": 1,
        "generator": "scripts/generate-flags-manifest.py",
        "command": "xenora run",
        "groups": GROUPS,
        "options": options,
    }


def scanned_run_flags(root: Path) -> set[str]:
    text = (root / RUNNER_RELATIVE).read_text(encoding="utf-8")
    return set(FLAG_PATTERN.findall(text))


def _scan_env(root: Path, directory: Path) -> set[str]:
    found: set[str] = set()
    if not (root / directory).is_dir():
        return found
    for source in sorted((root / directory).rglob("*.rs")):
        found.update(ENV_PATTERN.findall(source.read_text(encoding="utf-8", errors="replace")))
    return found


def scanned_cli_env(root: Path) -> set[str]:
    return _scan_env(root, CLI_SOURCE_RELATIVE)


def scanned_runtime_env(root: Path) -> set[str]:
    found: set[str] = set()
    for directory in RUNTIME_ENV_ROOTS:
        found |= _scan_env(root, directory)
    return found


def verify(root: Path) -> list[str]:
    """Cross-check the curated tables against the Rust sources."""
    errors: list[str] = []
    manifest = build_manifest()
    options = manifest["options"]

    ids = [option["id"] for option in options]
    duplicates = sorted({value for value in ids if ids.count(value) > 1})
    for duplicate in duplicates:
        errors.append(f"duplicate option id {duplicate}")

    known_ids = set(ids)
    group_ids = {group["id"] for group in GROUPS}
    for option in options:
        if option["group"] not in group_ids:
            errors.append(f"{option['id']}: unknown group {option['group']}")
        for reference in option["excludes"] + option["requires"]:
            if reference not in known_ids:
                errors.append(f"{option['id']}: references unknown option {reference}")
        if option["flag"] and not option["flag"].startswith("--"):
            errors.append(f"{option['id']}: a flag must start with --")
        if option["env"] and not ENV_PATTERN.fullmatch(option["env"]):
            errors.append(f"{option['id']}: invalid environment variable name")
        if option["flag"] is None and option["env"] is None:
            errors.append(f"{option['id']}: needs a flag or an environment variable")
        value = option["value"]
        if value["kind"] != "switch" and value["arity"] < 1:
            errors.append(f"{option['id']}: a value option needs arity >= 1")
        if value["kind"] == "enum" and not value["choices"]:
            errors.append(f"{option['id']}: an enum needs choices")
        if value["minimum"] is not None and value["maximum"] is not None:
            if value["minimum"] > value["maximum"]:
                errors.append(f"{option['id']}: minimum exceeds maximum")
        seen_choices: set[str] = set()
        for choice in value["choices"]:
            if choice["value"] in seen_choices:
                errors.append(f"{option['id']}: duplicate choice {choice['value']}")
            seen_choices.add(choice["value"])

    declared_flags = {option["flag"] for option in options if option["flag"]}
    source_flags = scanned_run_flags(root)
    for missing in sorted(source_flags - declared_flags):
        errors.append(f"{RUNNER_RELATIVE}: {missing} is parsed but not declared in the manifest")
    for stale in sorted(declared_flags - source_flags):
        errors.append(f"{stale} is declared but no longer parsed by {RUNNER_RELATIVE}")

    declared_env = {option["env"] for option in options if option["env"]}
    cli_env = scanned_cli_env(root)
    for missing in sorted(cli_env - declared_env - set(INTERNAL_ENV)):
        errors.append(f"crates/cli/src reads {missing} but it is neither declared nor classified internal")
    for stale in sorted(set(INTERNAL_ENV) - cli_env):
        errors.append(f"{stale} is classified internal but the CLI no longer reads it")
    runtime_env = scanned_runtime_env(root)
    for missing in sorted(declared_env - cli_env - runtime_env):
        errors.append(f"{missing} is declared but no scanned Rust source reads it")

    return errors


def render(document: dict) -> str:
    return json.dumps(document, indent=2, ensure_ascii=False) + "\n"


def manifest_changes(committed: dict, generated: dict) -> list[str]:
    changes: list[str] = []
    committed_options = {option["id"]: option for option in committed.get("options", [])}
    generated_options = {option["id"]: option for option in generated.get("options", [])}
    for missing in sorted(committed_options.keys() - generated_options.keys()):
        changes.append(f"remove {missing} (no longer declared)")
    for added in sorted(generated_options.keys() - committed_options.keys()):
        changes.append(f"add {added}")
    for changed in sorted(committed_options.keys() & generated_options.keys()):
        if committed_options[changed] != generated_options[changed]:
            changes.append(f"update {changed}")
    for key in ("schemaVersion", "generator", "command"):
        if committed.get(key) != generated.get(key):
            changes.append(f"update {key}")
    if committed.get("groups") != generated.get("groups"):
        changes.append("update groups")
    return changes


def main(argv: list[str] | None = None, *, root: Path = ROOT) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify the checked-in manifest instead of rewriting it",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help=f"manifest path (default: {MANIFEST_RELATIVE})",
    )
    args = parser.parse_args(argv)
    manifest_path = args.manifest if args.manifest is not None else root / MANIFEST_RELATIVE

    errors = verify(root)
    if errors:
        print("flags-manifest: the curated table does not match the sources:", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        print("flags-manifest: update scripts/generate-flags-manifest.py and regenerate.", file=sys.stderr)
        return 1

    generated = build_manifest()
    if args.check:
        if not manifest_path.is_file():
            print(f"flags-manifest: {manifest_path} is missing; regenerate it.", file=sys.stderr)
            return 1
        committed = json.loads(manifest_path.read_text(encoding="utf-8"))
        if committed == generated:
            print(f"flags-manifest: {manifest_path} is up to date "
                  f"({len(generated['options'])} options).")
            return 0
        print(f"flags-manifest: {manifest_path} is stale; regenerate it.", file=sys.stderr)
        for change in manifest_changes(committed, generated):
            print(f"  - {change}", file=sys.stderr)
        return 1

    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    manifest_path.write_text(render(generated), encoding="utf-8")
    print(f"flags-manifest: wrote {manifest_path} ({len(generated['options'])} options).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
