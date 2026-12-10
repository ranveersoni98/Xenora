#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate docs/nexus/cli-app-parity-matrix.{md,json} from the entry table below.

Run: python3 scripts/audit/nexus_parity.py [--check]
--check exits 1 if the committed files differ from regeneration (drift gate).
Entry statuses are final NEXUS states; every 'complete' claim is backed by the
tests named in the row and recorded in docs/nexus/validation.md.
"""
import json, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT_MD = ROOT / "docs/nexus/cli-app-parity-matrix.md"
OUT_JSON = ROOT / "docs/nexus/cli-app-parity-matrix.json"

def e(id, cli, typ, vis, src, swift, route, deps, val, tests, status):
    return dict(id=id, cli=cli, type=typ, visibility=vis, source=src,
                swift_surface=swift, route=route, dependencies=deps,
                validation=val, tests=tests, status=status)

# status: complete | partial | missing | not-applicable | backend-unsupported
E = [
 # ---- xenora top level ----
 e("top.info","xenora info","subcommand, no args inspected","public","crates/cli/src/main.rs:26-33","Tools window: version line from bundled xenora-cli","cli-subprocess","bundled xenora-cli","Trailing args ignored by CLI; app passes none","ToolsCommandTests","complete"),
 e("top.usage","xenora <missing|unknown>","usage to stderr, exit 2","public","crates/cli/src/main.rs:137-142","No UI control; shell-equivalent is the copyable CLI command preview (exit 2 shown in tools output)","none","-","CLI behaviour; app never constructs unknown subcommands","LaunchConfigurationTests (preview)","not-applicable"),
 e("top.demo","xenora demo","subcommand, no options (trailing ignored)","public","crates/cli/src/demo.rs:34; main.rs:35-41","Developer tools: Run Demo button, streamed output","cli-subprocess","Metal device for fixtures","Exit 0/1 from worker surfaced verbatim","ToolsCommandTests","complete"),
 # ---- inspect ----
 e("inspect.path","xenora inspect <path>","positional path, required","public","crates/cli/src/main.rs:150-153","Inspector (existing) via CLI text + FFI compat JSON","cli-subprocess+ffi","-","Missing path -> exit 2 in CLI","InspectionInputTests","complete"),
 e("inspect.format-text","xenora inspect --format text","enum, default text","public","crates/cli/src/main.rs:184","Header inspection (existing, ProgramRunner.inspectHeaders)","cli-subprocess","bundled xenora-cli","Unknown format -> exit 2","ProgramRunnerTests","complete"),
 e("inspect.format-json","xenora inspect --format compat-json","enum; JSON object stdout; rejected PE still structured","public","crates/cli/src/main.rs:190-212","Compatibility report view (existing) via FFI xenora_compat_report_executable; Tools also offers CLI form","ffi+cli-subprocess","256 MiB regular-file bound (CLI)","File read/size errors -> exit 1","CompatibilityReportTests","complete"),
 # ---- doctor ----
 e("doctor.json","xenora doctor --json","bool, default off; schema_version 1","public","crates/cli/src/doctor.rs:22-23,1423-1468","Diagnostics window: parsed checks/facts table","cli-subprocess","bundled xenora-cli","Mutually exclusive with --markdown; repeat -> exit 2","DoctorReportTests","complete"),
 e("doctor.markdown","xenora doctor --markdown","bool, default off","public","crates/cli/src/doctor.rs:22-23","Diagnostics window: Markdown output view + save panel","cli-subprocess","-","Exclusive with --json","DoctorReportTests","complete"),
 e("doctor.verbose","xenora doctor --verbose","bool, default off","public","crates/cli/src/doctor.rs:154,1228-1246","Diagnostics toggle (adds development-tool checks)","cli-subprocess","-","Repeat -> exit 2","DoctorReportTests","complete"),
 e("doctor.self-test","xenora doctor --self-test","bool, default off; 9 bounded probes","public","crates/cli/src/doctor.rs:155,890-962","Diagnostics toggle; probe results shown as checks","cli-subprocess","temp dir write","Repeat -> exit 2","DoctorReportTests","complete"),
 e("doctor.pe","xenora doctor --pe <PATH>","path, optional","public","crates/cli/src/doctor.rs:171-175,781-788","Diagnostics file picker (never prints path in report)","cli-subprocess","readable AMD64 PE32+","Non-empty, not -- prefixed; FAIL check exit 1 if invalid","DoctorReportTests","complete"),
 e("doctor.mgc","xenora doctor --microsoft-game-config <PATH>","path, requires --pe","public","crates/cli/src/doctor.rs:180-182","Diagnostics picker, enabled only with pe","cli-subprocess","--pe","Requires --pe; bounded XML subset validation","LaunchConfigurationTests","complete"),
 e("doctor.content","xenora doctor --content <PATH>","path, optional","public","crates/cli/src/doctor.rs:791-798","Diagnostics directory picker","cli-subprocess","readable dir","FAIL check if unreadable","DoctorReportTests","complete"),
 e("doctor.save-dir","xenora doctor --save-dir <PATH>","path, optional","public","crates/cli/src/doctor.rs:799-806","Diagnostics directory picker","cli-subprocess","readable dir","Read-only check; write access unchecked by CLI","DoctorReportTests","complete"),
 e("doctor.output","xenora doctor --output <PATH>","path, optional","public","crates/cli/src/doctor.rs:160,193-195","Diagnostics save panel (explicit user action; nothing auto-shared)","cli-subprocess","-","Write failure -> exit 1","DoctorReportTests","complete"),
 e("doctor.exit","xenora doctor exit codes","0 no FAIL / 1 any FAIL / 2 usage","public","crates/cli/src/doctor.rs:11","Diagnostics banner distinguishes pass/fail/usage from exit code + parsed summary","cli-subprocess","-","-","DoctorReportTests","complete"),
 # ---- profiles (guest profiles) ----
 e("profiles.list","xenora profiles list [--root]","subcommand; root: flag > XENORA_PROFILE_ROOT, absolute","public","crates/cli/src/profiles.rs:9-13,72-89","Profiles tool: list from chosen root (default when env set)","cli-subprocess","absolute root dir","Other options -> exit 2; --help first arg only","ToolsCommandTests","complete"),
 e("profiles.inspect","xenora profiles inspect KEY [--root]","positional key","public","crates/cli/src/profiles.rs:44-50,103-106","Profiles tool: inspect fields","cli-subprocess","existing profile","Key non-empty, not --, UTF-8","ToolsCommandTests","complete"),
 e("profiles.create","xenora profiles create KEY --display-name [--locale] [--region]","create; display-name required","public","crates/cli/src/profiles.rs:54-82; crates/profile/src/lib.rs:98-124","Profiles tool: create form with same validation hints","cli-subprocess","store limits (gamertag <=64B, locale 2..35B, region XX|NNN)","Single-use options; values non-empty/not --","ToolsCommandTests","complete"),
 e("profiles.help","xenora profiles --help","first-arg only, stdout, exit 0","public","crates/cli/src/profiles.rs:130-133","Tools shows app preview; CLI equivalent in command preview","cli-subprocess","-","Elsewhere --help is unknown option -> 2","ToolsCommandTests","not-applicable"),
 # ---- saves ----
 e("saves.list","xenora saves list [--root][--session]","subcommand; root: flag > XENORA_SAVE_ROOT","public","crates/cli/src/saves.rs:9-14,73-88","Saves tool: session/container table","cli-subprocess","absolute env root (flag root unchecked by CLI - mirrored)","--container/--file/--previous invalid here","ToolsCommandTests","complete"),
 e("saves.inspect","xenora saves inspect --container NAME","requires --container","public","crates/cli/src/saves.rs:125-131","Saves tool: container detail","cli-subprocess","-","--file/--previous forbidden","ToolsCommandTests","complete"),
 e("saves.backup","xenora saves backup --container NAME --file PATH [--previous]","backup to host file","public","crates/cli/src/saves.rs:43-49","Saves tool: backup with save panel; --previous toggle","cli-subprocess","-","Duplicate --previous rejected by CLI","ToolsCommandTests","complete"),
 e("saves.restore","xenora saves restore --container NAME --file PATH","restore from host file (destructive to container)","public","crates/cli/src/saves.rs:97-106","Saves tool: restore behind confirmation dialog","cli-subprocess","file picker","--previous forbidden; confirm required in UI","ToolsCommandTests","complete"),
 # ---- present / probe / shaders / imports ----
 e("present.mode","xenora present --mode headless|window","enum, default headless","public","crates/cli/src/present.rs:30,65-103","Tools: presentation demo (headless default; window opens CLI window)","cli-subprocess","window needs ARM64 macOS AppKit path in CLI","Invalid -> exit 2","ToolsCommandTests","complete"),
 e("present.resolution","xenora present --resolution 1080p|1440p","preset enum","public","crates/cli/src/present.rs:69-78","Tools picker; may combine with width/height (last wins, unlike run)","cli-subprocess","-","Only 1080p/1440p","ToolsCommandTests","complete"),
 e("present.width-height","xenora present --width N --height N","1..=4096, defaults 320x240","public","crates/cli/src/present.rs:79-84,104-106","Tools fields","cli-subprocess","-","Non-numeric/out of range -> exit 2","ToolsCommandTests","complete"),
 e("present.fullscreen","xenora present --fullscreen","bool","public","crates/cli/src/present.rs:87-91","Tools toggle (window mode only in effect)","cli-subprocess","window mode","Silently ignored headless by CLI","ToolsCommandTests","complete"),
 e("present.frames","xenora present --frames N","1..=3600, default 120","public","crates/cli/src/present.rs:91-109","Tools field","cli-subprocess","-","Out of range -> exit 2","ToolsCommandTests","complete"),
 e("probe.pe","xenora probe --pe <path>","path, required","public","crates/cli/src/main.rs:46-94","Tools: probe with exe picker","cli-subprocess","-","Missing -> exit 2","ToolsCommandTests","complete"),
 e("probe.mode","xenora probe --mode static","enum, default static; only static accepted","public","crates/cli/src/main.rs:96-99","Tools: fixed Static (only supported value, shown not editable)","cli-subprocess","-","Other -> exit 2 with supported message","ToolsCommandTests","complete"),
 e("probe.report","xenora probe --report <dir>","path, default diagnostics/probe","public","crates/cli/src/main.rs:15,112-128","Tools: report dir picker + Reveal in Finder","cli-subprocess","-","Missing value -> exit 2","ToolsCommandTests","complete"),
 e("shaders.coverage","xenora shaders coverage [--json]","subcommand; exact arg forms only","public","crates/cli/src/shaders.rs:11,15-27","Developer tools: coverage text/JSON","cli-subprocess","-","Other forms -> exit 2","ToolsCommandTests","complete"),
 e("shaders.inspect","xenora shaders inspect <gfx1030.bin>","regular file <=1MiB","public","crates/cli/src/shaders.rs:101-148","Developer tools: file picker + listing","cli-subprocess","-","Read/decode failure -> exit 1","ToolsCommandTests","complete"),
 e("imports.sync","xenora imports sync [--report][--check]","default diagnostics/probe; needs imports.csv","public","crates/cli/src/main.rs:490-555","Developer tools: sync/check with report dir picker","cli-subprocess","probe output first","--check writes nothing; stale -> exit 1","ToolsCommandTests","complete"),
 e("imports.generate","xenora imports generate (--pe|--csv)[--out][--check]","check requires --csv","public","crates/cli/src/main.rs:329-488","Developer tools: source picker, out dir, check toggle; --pe+--csv both given: CLI prefers --pe (UI prevents)","cli-subprocess","-","Neither source -> exit 2; --check+--pe -> exit 2","ToolsCommandTests","complete"),
 e("imports.metadata","xenora imports metadata sync [--out]","bare sync token optional anywhere","public","crates/cli/src/main.rs:246-300","Developer tools: metadata sync with out dir","cli-subprocess","-","Unknown token -> exit 2","ToolsCommandTests","complete"),
 e("imports.verify","xenora imports verify","no options (extras warn only)","public","crates/cli/src/main.rs:302-327","Developer tools: run verification","cli-subprocess","-","Failure count >0 -> exit 1","ToolsCommandTests","complete"),
 # ---- xenora run: public ----
 e("run.pe","xenora run --pe <exe>","path, required, single-use","public","crates/cli/src/runner.rs:417-419,686","Executable picker + Library selection (existing)","cli-subprocess","-","Missing -> usage exit 2","ProgramRunnerTests","complete"),
 e("run.experimental","xenora run --experimental","bool, required","public","crates/cli/src/runner.rs:581,599-601","Always emitted; shown in command preview (not a toggle - CLI rejects absence)","cli-subprocess","-","Duplicate -> unknown-argument error","LaunchConfigurationTests","complete"),
 e("run.mgc","xenora run --microsoft-game-config <path>","path, program-mode only","public","crates/cli/src/runner.rs:435-439,651-653,728-730","Launch advanced: config picker","cli-subprocess","hosted program (non-embedded-fixture PE)","Embedded fixture -> exit 2; bounded XML subset","LaunchConfigurationTests","complete"),
 e("run.package","xenora run --package <module>...","repeatable; <=255 (Swift bound mirrors CLI MAX_PACKAGE_MODULES-1 check at run)","public","crates/cli/src/runner.rs:421-427,1202-1206","Companion DLL editor (existing)","cli-subprocess","program mode","Non-empty; Swift: printable ASCII basename<=255, no dup case-fold","ProgramRunnerTests","complete"),
 e("run.module","xenora run --module <name>=<path>...","repeatable UTF-8 name=path","public","crates/cli/src/runner.rs:97-113,428-434","Launch advanced: provisioned module rows","cli-subprocess","closed-world store bounds","BOTH parts non-empty","LaunchConfigurationTests","complete"),
 e("run.system-fixture","xenora run --system-fixture <name>=<path>...","repeatable","public","crates/cli/src/runner.rs:428-434","Launch advanced rows (kind picker)","cli-subprocess","same bounds as --module","Same parser","LaunchConfigurationTests","complete"),
 e("run.runtime-image","xenora run --runtime-image <name>=<path>...","repeatable","public","crates/cli/src/runner.rs:428-434","Launch advanced rows (kind picker)","cli-subprocess","identity-checked DLL","Same parser","LaunchConfigurationTests","complete"),
 e("run.com-inproc","xenora run --com-inproc <CLSID>=<dll>...","<=64 distinct; canonical GUID; dll basename 5..128 [A-Za-z0-9._-] lowercase .dll","public","crates/cli/src/runner.rs:116-162,451-459","Launch advanced COM rows with GUID validation","cli-subprocess","program mode; module must be admitted via --package/--module","Invalid GUID/basename -> exit 2","LaunchConfigurationTests","complete"),
 e("run.fixture-data","xenora run --fixture-data <name>=<path>...","<=16 distinct; name<=128 [A-Za-z0-9._-], not leading '.', suffix .txt/.xml/.json/.config; <=4MiB total","public","crates/cli/src/runner.rs:197-222,440-449","Launch advanced fixture-data rows","cli-subprocess","not with --gdk-runtime image","Forbidden with gdk image; program only","LaunchConfigurationTests","complete"),
 e("run.gdk-runtime","xenora run --gdk-runtime none|synthetic|image","enum, default none (omitted = none)","public","crates/cli/src/runner.rs:534-544","Launch advanced picker (None/Synthetic/Image)","cli-subprocess","-","Invalid/repeat -> exit 2","LaunchConfigurationTests","complete"),
 e("run.runtime-fixture","xenora run --runtime-fixture none|diagnostics","enum, default none; requires synthetic","public","crates/cli/src/runner.rs:545-555,609-619","Launch advanced picker, disabled unless synthetic","cli-subprocess","--gdk-runtime synthetic","Exclusive with both private-exports flags","LaunchConfigurationTests","complete"),
 e("run.refuse-private","xenora run --refuse-private-runtime-exports","bool; requires synthetic","public","crates/cli/src/runner.rs:556-558,603-608","Launch advanced toggle (mutually exclusive group)","cli-subprocess","synthetic","Exclusive with runtime-fixture diagnostics + private-exports","LaunchConfigurationTests","complete"),
 e("run.private-exports","xenora run --private-runtime-exports","bool; requires synthetic","public","crates/cli/src/runner.rs:559-561,622-638","Launch advanced toggle (mutually exclusive group)","cli-subprocess","synthetic","Exclusive with both other flags","LaunchConfigurationTests","complete"),
 e("run.env","xenora run --env NAME=VALUE...","repeatable; <=256; name<=32767 UTF16 units, no =/NUL; total <=512K","public","crates/cli/src/startup_environment.rs:23-35,94-131","Guest environment editor (existing) + redaction note in preview/export","cli-subprocess","program mode","Swift adds: non-empty name, no =/NUL; CLI reserved-name check","GuestEnvironmentTests (ProgramRunnerTests)","complete"),
 e("run.trace","xenora run --trace","bool","public","crates/cli/src/runner.rs:582","Independent Trace toggle in launch advanced (was coupled to Metal HUD; HUD still reads trace stage)","cli-subprocess","-","Duplicate -> error","LaunchConfigurationTests","complete"),
 e("run.startup-report","xenora run --startup-report","bool, supervisor-only","public","crates/cli/src/runner.rs:583,665-667","Always on for bundled worker (existing); parsed startup/compat records shown","cli-subprocess","bundled worker","With --worker invalid","ProgramRunnerTests","complete"),
 e("run.max-steps","xenora run --max-steps <n>","program: >=1 unbounded default; fixture: 1..=10000 default 100","public","crates/cli/src/runner.rs:461-468,734-774","Launch advanced field: omitted vs explicit preserved","cli-subprocess","-","0 -> exit 2","LaunchConfigurationTests","complete"),
 e("run.wall-seconds","xenora run --wall-seconds <n>","1..=3600, default 15","public","crates/cli/src/runner.rs:468-475,775-778","Launch advanced field (default 15 shown; omitted unless changed)","cli-subprocess","program mode only","Fixture mode -> exit 2; app Stop button also terminates earlier","LaunchConfigurationTests","complete"),
 e("run.sha256","xenora run --sha256 <64hex>","exactly 64 hex digits","public","crates/cli/src/runner.rs:366-382,491-497,1170-1174","Launch advanced field + 'compute from file' helper (SHA-256 of selected exe)","cli-subprocess","forces program mode","Mismatch -> exit 125 (program)","LaunchConfigurationTests","complete"),
 e("run.max-exe-bytes","xenora run --max-executable-bytes <n>","u64 >0 and <u64::MAX, default 1GiB","public","crates/cli/src/runner.rs:475-482; DEFAULT 1024^3 :50","Launch advanced field (bytes, omitted = CLI default)","cli-subprocess","-","0/u64::MAX -> exit 2","LaunchConfigurationTests","complete"),
 e("run.max-mapped-bytes","xenora run --max-mapped-image-bytes <n>","u64 >0, default loader budget","public","crates/cli/src/runner.rs:483-490","Launch advanced field (omitted = CLI default)","cli-subprocess","-","0 -> exit 2","LaunchConfigurationTests","complete"),
 e("run.graphics-backend","xenora run --graphics-backend reference|metal","enum, default reference","public","crates/cli/src/runner.rs:504-510; runner_graphics.rs:40-46","Picker (existing), reference omitted (=default), metal emitted","cli-subprocess","fixture mode rejects","Invalid -> exit 2","ProgramRunnerTests","complete"),
 e("run.present-window","xenora run --present-window","bool; requires metal","public","crates/cli/src/runner.rs:592,758-760","Launch presentation group toggle, disabled unless metal","cli-subprocess","--graphics-backend metal","Without metal -> exit 2","LaunchConfigurationTests","complete"),
 e("run.resolution","xenora run --resolution 1080p|1440p","preset; requires metal; conflicts width/height","public","crates/cli/src/runner.rs:511-517,679-681,761-768","Launch presentation picker (mutually exclusive with custom size)","cli-subprocess","metal","Combined with width -> exit 2","LaunchConfigurationTests","complete"),
 e("run.width-height","xenora run --width <n> --height <n>","1..=4096 each, must be together, require metal","public","crates/cli/src/runner.rs:518-533,682-684","Launch presentation fields","cli-subprocess","metal","Only one given -> exit 2","LaunchConfigurationTests","complete"),
 e("run.fullscreen","xenora run --fullscreen","bool; requires present-window","public","crates/cli/src/runner.rs:593,769-771","Launch presentation toggle","cli-subprocess","--present-window + metal","Without present-window -> exit 2","LaunchConfigurationTests","complete"),
 e("run.export-guest-file","xenora run --export-guest-file <guest> <host>","single-use; <=16MiB; new UTF-8 filename in existing dir","public","crates/cli/src/runner.rs:498-503,669-671","Guest file export editor (existing)","cli-subprocess","supervisor+program","Swift: C:\\ absolute guest path validation","ProgramRunnerTests","complete"),
 e("run.program-args","xenora run -- <args>...","verbatim remainder, UTF-8","public","crates/cli/src/runner.rs:572-580","Program arguments editor (existing)","cli-subprocess","-","NUL rejected by app before spawn","ProgramArgumentsTests","complete"),
 e("run.metal-hud","xenora run --metal-hud","bool; embedded-fixture mode only","public","crates/cli/src/runner.rs:591,779-781,921","Not a launch control: app fixtures run in-process via FFI where Swift Metal HUD overlay applies; documented in Developer panel","ffi","embedded fixture only","Program mode -> exit 2 (app never emits it for program runs)","-","not-applicable"),
 e("run.worker-internal","xenora run --worker/--program/--startup-report-worker/--guest-file-export-worker","internal supervisor->worker flags","internal","crates/cli/src/runner.rs:562-595,639-641,875-979","Never exposed; supervisor process constructs them itself","cli-subprocess (internal)","-","Worker forms rejected on supervisor forms","-","not-applicable"),
 # ---- xenora-pe-session ----
 e("pesession.pe","xenora-pe-session --pe <exe> --experimental","both required","public","crates/cli/src/bin/xenora-pe-session/main.rs:25,85-108,206-208","Authored PE Session (existing)","cli-subprocess","bundled xenora-pe-session","Missing -> exit 2","AuthoredPESessionTests","complete"),
 e("pesession.package-pin","xenora-pe-session --package <dll> [64hexpin]...","optional pin iff next token not --*","public","crates/cli/src/bin/xenora-pe-session/main.rs:97-114","Authored companions rows gain optional SHA-256 pin field","cli-subprocess","pin must parse hex if consumed","Gotcha mirrored: pin field only fills when set","AuthoredPESessionTests","complete"),
 e("pesession.sha256","xenora-pe-session --sha256 <64hex>","entry pin only, not auth gate","public","crates/cli/src/bin/xenora-pe-session/main.rs:33-35","Authored advanced field + compute helper","cli-subprocess","-","Invalid hex -> exit 2","AuthoredPESessionTests","complete"),
 e("pesession.startup-file","xenora-pe-session --startup-file <guest> <host>...","repeatable pairs","public","crates/cli/src/bin/xenora-pe-session/main.rs:135-140","Authored advanced rows","cli-subprocess","-","Guest path via export_guest_path rules","AuthoredPESessionTests","complete"),
 e("pesession.gdk","xenora-pe-session --gdk-runtime none|synthetic","enum default none; IMAGE REJECTED here (differs from run)","public","crates/cli/src/bin/xenora-pe-session/main.rs:122-129","Authored advanced picker (None/Synthetic only)","cli-subprocess","-","image -> exit 2 with filter message","AuthoredPESessionTests","complete"),
 e("pesession.phase-seconds","xenora-pe-session --phase-seconds <1..=60>","u64, default 15","public","crates/cli/src/bin/xenora-pe-session/main.rs:28-29","Authored advanced field","cli-subprocess","-","Out of range -> exit 2; deadline -> exit 124","AuthoredPESessionTests","complete"),
 e("pesession.max-steps","xenora-pe-session --max-steps <1..=10000000>","default 2000000","public","crates/cli/src/bin/xenora-pe-session/main.rs:26-27,177","Authored advanced field","cli-subprocess","-","Out of range -> exit 2","AuthoredPESessionTests","complete"),
 e("pesession.pixels-present","xenora-pe-session --pixels | --present","mutually exclusive; --present = XPF1 binary framing","public","crates/cli/src/bin/xenora-pe-session/main.rs:218-220; present.rs:9-40","Existing: authored panel --pixels, LiveGuest --present","cli-subprocess","-","Both -> exit 2","AuthoredPESessionTests","complete"),
 e("pesession.deterministic-clock","xenora-pe-session --deterministic-clock","bool; forced by replay/record modes","public","crates/cli/src/bin/xenora-pe-session/main.rs:248","Authored advanced toggle (was always-on invisible; now explicit, default on)","cli-subprocess","-","-","AuthoredPESessionTests","complete"),
 e("pesession.frame-profile","xenora-pe-session --frame-profile","bool","public","crates/cli/src/bin/xenora-pe-session/main.rs:141-143; supervisor.rs:65-67","Authored advanced toggle","cli-subprocess","worker forwards","-","AuthoredPESessionTests","complete"),
 e("pesession.replay","xenora-pe-session --replay <path>","single-use, supervisor-only; <=64 decimal inputs","public","crates/cli/src/bin/xenora-pe-session/main.rs:209-211; persistent_session/replay.rs","Authored replay picker (existing)","cli-subprocess","deterministic clock forced","Worker+replay -> exit 2","AuthoredPESessionBundleTests","complete"),
 e("pesession.record-replay","xenora-pe-session --record-replay <host-path>","requires interactive supervisor, not with --replay","public","crates/cli/src/bin/xenora-pe-session/main.rs:212-214","Authored: record toggle writing via CLI (in addition to app replay-plan export)","cli-subprocess","interactive session","With --replay/worker -> exit 2","AuthoredPESessionTests","complete"),
 e("pesession.env-stdin","xenora-pe-session --env.../--stdin-file/--export-guest-file/--graphics-backend/-- <args>","as documented in usage","public","crates/cli/src/bin/xenora-pe-session/main.rs:25","Existing authored configuration","cli-subprocess","-","stdin file <=1MiB regular file","AuthoredPESessionTests","complete"),
 e("pesession.worker-internal","xenora-pe-session --worker/--guest-file-export-worker","internal","internal","crates/cli/src/bin/xenora-pe-session/main.rs:222-230; supervisor.rs:44-89","Never exposed","cli-subprocess (internal)","-","Supervisor checks"," -","not-applicable"),
 # ---- xenora-session ----
 e("session.workload","xenora-session --workload persistent|reopen|threaded","enum, default persistent","public","crates/cli/src/bin/xenora-session/main.rs:19-25,140-148","Developer tools: embedded session runner (binary now bundled)","cli-subprocess","bundled xenora-session (added to build-app.sh)","Duplicate/invalid -> exit 2","ToolsCommandTests","complete"),
 e("session.backend","xenora-session --backend metal|reference","enum, default metal","public","crates/cli/src/bin/xenora-session/main.rs:148-152","Developer tools picker","cli-subprocess","-","Single-use","ToolsCommandTests","complete"),
 e("session.steps","xenora-session --steps <1..=1000000>","default 1000000","public","crates/cli/src/bin/xenora-session/main.rs:127","Developer tools field","cli-subprocess","-","Out of range -> exit 2","ToolsCommandTests","complete"),
 e("session.frame-dir","xenora-session --frame-dir <PATH>","must not exist; PPM export, rollback on failure","public","crates/cli/src/bin/xenora-session/main.rs:521-539,416-447","Developer tools dir picker + Reveal","cli-subprocess","-","Exists -> exit 2","ToolsCommandTests","complete"),
 e("session.interactive","xenora-session --interactive","stdin line protocol (left/right/stop), EOF ends","public","crates/cli/src/bin/xenora-session/main.rs:23,293-295","Developer tools: Left/Right/Stop buttons writing to child stdin","cli-subprocess","conflicts replay/positionals","Conflicts -> exit 2","ToolsCommandTests","partial"),
 e("session.replay","xenora-session --replay <path>","xenora-session-v1 file (byte format UNKNOWN - app passes path only)","public","crates/cli/src/bin/xenora-session/main.rs:165-168; replay.rs","Developer tools replay picker (path passed to CLI)","cli-subprocess","supervisor only","Conflicts with positionals","ToolsCommandTests","complete"),
 e("session.directions","xenora-session left|right (<=32)","positional, default 'left right left'","public","crates/cli/src/bin/xenora-session/main.rs:155-172","Developer tools direction list editor","cli-subprocess","-","Unknown/>32 -> exit 2","ToolsCommandTests","complete"),
 e("session.worker-internal","xenora-session --session-worker","hidden first arg, XSP2 wire","internal","crates/cli/src/bin/xenora-session/main.rs:26,320-338","Never exposed","cli-subprocess (internal)","-","-","-","not-applicable"),
 # ---- env vars ----
 e("env.audio-output","XENORA_AUDIO_OUTPUT unset|coreaudio|offline (invalid=error)","stable user-facing","public","docs/configuration.md:28-40; doctor.rs:1540-1548","Settings: Audio output picker applied to CLI subprocess env; Doctor shows raw state","cli-subprocess env","-","Invalid reported by doctor as FAIL","DoctorReportTests","complete"),
 e("env.audio-interp","XENORA_AUDIO_INTERPOLATION linear|cubic","default linear","public","docs/configuration.md:33; doctor.rs:1550-1559","Settings picker, same route","cli-subprocess env","-","-","DoctorReportTests","complete"),
 e("env.save-root","XENORA_SAVE_ROOT absolute path","fallback for saves CLI + guest save service","public","crates/cli/src/saves.rs:76-82","Saves tool root field defaults from env presence (value shown only as configured/not; user picks explicit --root)","cli-subprocess env","-","Env must be absolute; --root flag unchecked by CLI","ToolsCommandTests","complete"),
 e("env.profile-root","XENORA_PROFILE_ROOT absolute path","fallback for profiles CLI","public","crates/cli/src/profiles.rs:84-89","Profiles tool root field, same treatment","cli-subprocess env","-","Must be absolute","ToolsCommandTests","complete"),
 e("env.diagnostic","XENORA_*_TRACE / Phoenix experiment toggles (dozens)","diagnostic, unstable, default off","internal","docs/configuration.md:49-55","Developer panel: text field list shown in command preview only, never set by app defaults; values inherited from launch env, redacted in exports","cli-subprocess env (inherit)","-","CLI doctor never dumps values","-","not-applicable"),
 e("env.cli-override","XENORA_CLI / XENORA_PE_SESSION (app worker overrides)","app-internal","internal","app/Sources/Xenora/ProgramRun.swift:175-194; AuthoredPESession.swift:544-552","Existing resolvers; Settings shows resolved paths","ffi/subprocess resolve","-","Empty ignored","AppModelTests","complete"),
 # ---- FFI groups (route evidence, not CLI parity per se) ----
 e("ffi.session","FFI session_create/destroy/inspect/run_trusted/textured/audio fixtures","51-fn surface, ABI v1","public","crates/ffi/include/xenora.h:191-390","Existing in-process fixture paths","ffi","-","Status codes; 0 handle invalid","AppModelTests etc.","complete"),
 e("ffi.frameloop-input","FFI frame loop + send_input/xinput/vibration/journal","states NONE..FAILED","public","crates/ffi/include/xenora.h:230-422","Existing FrameLoop (pause/resume are FFI frame-loop only - NOT program-run pause)","ffi","-","Frame count 1..=100000","FrameLoopSmoke via build-app --test","complete"),
 e("ffi.input-router","FFI input router (set_mode/key/mouse/device/raw/snapshot/publish)","modes 0-5, families 0-7, 4-device cap","public","crates/ffi/include/xenora.h:124-375","Partial: HostInput definitions exist, no Sources caller (tests only)","ffi","-","Key<=0x7F etc per header","HostInputTests","partial"),
 e("ffi.audio-vfs-resources","FFI audio queue/volume, VFS, texture/buffer resources","Gate5/6 groups","public","crates/ffi/include/xenora.h:433-659","Audio fixture playback existing; volume/VFS/resources have no UI surface (no guest-file caller in app flows)","ffi","-","Per-header bounds","AudioVfsCaptureTests (fixture only)","partial"),
 e("ffi.inspect","FFI xenora_inspect_executable / xenora_compat_report_executable","<=256MiB, two-call protocol","public","crates/ffi/include/xenora.h:424-431,673-704","Existing Inspector + CompatibilityReport","ffi","-","LIMIT_EXCEEDED on oversize","CompatibilityReportTests","complete"),
 # ---- app-only extensions ----
 e("app.library","App Library (items/folders/artwork/recents)","schema 1 library.json","app-only","app/Sources/Xenora/LibraryModel.swift:375-492","Existing; per-item settings now store full launch profile ref","app","-","Atomic writes; revision guard","LibraryModelTests","complete"),
 e("app.launch-profiles","App launch profiles (import/export)","schema 1 JSON, no secrets by default","app-only","app/Sources/Xenora/LaunchConfiguration.swift (new)","New: save/duplicate/import/export profiles; guest env values exported only if user checks include","app","-","Versioned Codable; migration from v1; unknown newer version rejected, never overwritten","LaunchProfileTests","complete"),
 e("app.live-presentation","Live Guest Presentation window / MetalFX fixtures / Media Player","app-only windows","app-only","app/Sources/Xenora/LiveGuestDisplayView.swift etc.","Existing; no CLI equivalent needed","ffi+cli-subprocess","-","-","Existing suites","not-applicable"),
 e("app.program-pause","Program pause/resume for `xenora run`","no backend support","app-only","crates/cli/src/runner.rs (no pause flag)","No control added; Stop (terminate) + Restart only, labelled honestly","cli-subprocess","-","FFI frame-loop pause is fixture-only and stays there","ProgramRunModelTests","not-applicable"),
]

def render_md():
    counts={}
    for r in E: counts[r["status"]]=counts.get(r["status"],0)+1
    lines=["# CLI / App parity matrix — Xenora (OPERATION NEXUS)",
    "",
    "Generated by `scripts/audit/nexus_parity.py` (run it to regenerate; `--check` is the drift gate).",
    "Baseline: branch `feat/nexus-swift-cli-parity` from `origin/fix/wave101-109-recovery` @ `8d2d24147` (PR #3103 merge).",
    "Statuses are final NEXUS states. `complete` means a working Swift surface drives the real bundled backend and is covered by the named tests; a visible control with no backend is never `complete`.",
    f"Counts: " + ", ".join(f"{k}={v}" for k,v in sorted(counts.items())) + f" (total {len(E)}).",
    "",
    "Route key: `cli-subprocess` = bundled `xenora-cli`/`xenora-pe-session`/`xenora-session` child process with typed argument arrays (never a shell string); `ffi` = in-process `CXenora` (fixtures/inspection only — user files never run in-process); `app` = persisted in the app only.",
    "",
    "Precedence (verified, `docs/configuration.md:9-13`): builtin default < `XENORA_*` environment < explicit CLI flag. There is no config file and no clap — parsers are hand-rolled per command, so duplicate-flag behaviour differs per command and is mirrored in validation/tests.",
    "",
    "| ID | CLI command / option | Type / default / range | Visibility | Source | Swift surface | Route | Dependencies | Validation | Tests | Status |",
    "|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in E:
        def c(s): return str(s).replace("|","\\|")
        lines.append(f"| {c(r['id'])} | `{c(r['cli'])}` | {c(r['type'])} | {c(r['visibility'])} | {c(r['source'])} | {c(r['swift_surface'])} | {c(r['route'])} | {c(r['dependencies'])} | {c(r['validation'])} | {c(r['tests'])} | **{r['status']}** |")
    lines += ["",
    "## Exclusions explained",
    "",
    "- **Internal worker flags** (`--worker`, `--program`, `--startup-report-worker`, `--guest-file-export-worker`, `--session-worker`, `XSP2`/`XPF1` wires): supervisor constructs them; exposing them would let users corrupt the private protocol. Marked `not-applicable`.",
    "- **`xenora run --metal-hud`**: embedded-fixture mode only (`runner.rs:779-781`). App fixtures run in-process via FFI and use the Swift Metal HUD overlay instead. Marked `not-applicable` for program runs.",
    "- **Program pause/resume**: backend has no such flag for `xenora run` (FFI frame-loop pause is fixture-only). App offers Stop/Restart only.",
    "- **Diagnostic `XENORA_*_TRACE` family**: unstable per `docs/configuration.md:49-55`; inherited from launch environment, shown redacted in previews, never set by app defaults.",
    "- **App-only windows** (Live Guest Presentation, MetalFX Temporal Fixture, Native Media Player, Library): native app extensions with no CLI counterpart; listed for completeness.",
    "",
    "## Known UNKNOWNs (not guessed)",
    "",
    "- `xenora-pe-session` line-protocol exact field grammar beyond `ready`/`frame`/`done` (R1 §10.1) — app parses the documented prefix fields it consumes and treats the rest as opaque text.",
    "- `xenora-session-v1` replay byte format (R1 §10.2/10.3) — app passes file paths to the CLI; byte-exact interop is the CLI's, not reimplemented in Swift.",
    "- Full `XENORA_*` enumeration in loader/metal crates (R1 §10.4) — unstable diagnostics, out of parity scope.",
    "- Child-environment inheritance is Foundation `Process` default (R2 UNKNOWN) — app now sets child env explicitly from launch env plus user settings, which removes the ambiguity for subprocess routes.",
    ""]
    return "\n".join(lines)+"\n"

EXPECTED_FLAGS = [
    # xenora run (runner.rs public usage)
    "--pe","--experimental","--microsoft-game-config","--package","--module","--system-fixture",
    "--runtime-image","--com-inproc","--fixture-data","--gdk-runtime","--runtime-fixture",
    "--private-runtime-exports","--refuse-private-runtime-exports","--env","--trace","--startup-report",
    "--max-steps","--wall-seconds","--sha256","--max-executable-bytes","--max-mapped-image-bytes",
    "--graphics-backend","--present-window","--resolution","--width","--height","--fullscreen",
    "--export-guest-file",
    # xenora-pe-session
    "--stdin-file","--startup-file","--phase-seconds","--pixels","--present","--deterministic-clock",
    "--frame-profile","--replay","--record-replay",
    # other xenora subcommands
    "--json","--markdown","--verbose","--self-test","--output","--content","--save-dir",
    "--root","--display-name","--locale","--region","--session","--container","--file","--previous",
    "--mode","--frames","--report","--check","--csv","--out",  # inspect --format omitted: text is CLI default, compat-json via FFI
    # xenora-session
    "--workload","--backend","--steps","--frame-dir","--interactive",
]

def flag_drift():
    """Every expected public flag must appear in the Swift command-construction
    sources (the single place flags are built), and in a matrix entry."""
    src = ""
    for name in ("LaunchConfiguration.swift","ToolsModel.swift","ProgramRun.swift","AuthoredPESession.swift","GuestEnvironment.swift"):
        src += (ROOT/"app/Sources/Xenora"/name).read_text()
    matrix = " ".join(r["cli"] for r in E)
    missing = [f for f in EXPECTED_FLAGS if f not in src or f not in matrix]
    return missing

def main():
    md=render_md()
    data={"generated_by":"scripts/audit/nexus_parity.py","baseline":"8d2d24147ca627fe46639c65f61e6019239b0bc6","branch":"feat/nexus-swift-cli-parity","entries":E}
    js=json.dumps(data,indent=2)+"\n"
    if "--check" in sys.argv:
        ok = OUT_MD.read_text()==md and OUT_JSON.read_text()==js
        missing = flag_drift()
        if missing:
            print(f"nexus parity: FLAG DRIFT missing from Swift sources or matrix: {missing}")
            ok = False
        print("nexus parity: OK" if ok else "nexus parity: DRIFT - regenerate with scripts/audit/nexus_parity.py")
        return 0 if ok else 1
    missing = flag_drift()
    if missing:
        print(f"warning: flag drift: {missing}")
    OUT_MD.write_text(md); OUT_JSON.write_text(js)
    counts={}
    for r in E: counts[r["status"]]=counts.get(r["status"],0)+1
    print(f"wrote {OUT_MD} and {OUT_JSON}: {counts} total={len(E)}")
    return 0

if __name__=="__main__": raise SystemExit(main())
