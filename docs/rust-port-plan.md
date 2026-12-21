# Rust port plan

This plan ports RaphiiWinUtils from Node 26 + TypeScript + six C# helpers to one Rust codebase. The
taskbar popup moves to NSH (TSX). The GPUI-CE VR overlay comes after the port and is out of scope here.

Estimated effort: about 5 weeks of focused work, in 9 phases. Every phase ends with a test gate. The
TypeScript service stays deployed until the cutover gate in phase 8 passes.

## Decisions

| Topic | Decision |
|---|---|
| Taskbar strip (mode, mic, earbud and lav-mic battery, left of the clock) | Port as a small native Rust window, parented to `Shell_TrayWnd` like today. No NSH. |
| Popup that the strip opens | NSH TSX window on NSH's **Win32 backend**. Replaces the WebView2 popup. |
| `dashboard.html` and browser access | Dropped. The home, audio, audio apps and wallpaper views are rewritten in TSX. `POST /dashboard/open-browser` and `GET /` go away. |
| HTTP, WebSocket and MQTT APIs used by other clients | Kept byte-compatible: Home Assistant, llama-swap (`/qwen/load-permission`), the desk panel (`/panel/ws`), the git pre-push hook (`/update/check`). |
| Photoshop | Dropped, not ported: the PhotoshopBridge helper, the UXP link and `/photoshop/ws`, and `plugins/photoshop-kipfel`. `/panel/ws` keeps sending `photoshop: null`, so the desk panel's message shape does not change. |
| Process layout | One `raphii-win-utils.exe`. `run` starts the service. The service starts `raphii-win-utils.exe tray` as a child process in a kill-on-close job object. A tray crash restarts the tray, not the service, as today. |
| VR overlay | After the port, on GPUI-CE. Not part of this plan. |

### Why the popup uses NSH's Win32 backend, not GPUI-CE

NSH's GPUI backend cannot run on GPUI-CE today, and it would not help the tray:

- `nsh-platform-gpui` targets `gpui-fast`, a separate GPUI fork. GPUI-CE moved its text system to
  Parley, and NSH's GPUI backend depends on the old one in about 60 places (`text.rs`,
  `text_input.rs`, `canvas.rs`). The estimate for a port is 2 to 4 weeks, unverified by a build.
- The GPUI backend ignores tray commands: `crates/gpui/nsh-platform-gpui/src/chrome.rs:445` in the
  NSH repo says "The host app owns the tray and global shortcuts".
- NSH's Win32 backend has popup windows (`kind: "popup"`, `closeOnBlur`, `level: "aboveDock"`) and
  needs no GPUI at all.

The tray never appears in VR, so it needs no shared GPUI fork. Whether the overlay UI is written in
TSX (port NSH's GPUI backend to GPUI-CE) or in GPUI-CE Rust views is a decision for after the port.

## Target layout

```text
Cargo.toml                 workspace
crates/rwu-core/           pure logic, no Windows calls; tests run on any OS
crates/rwu-windows/        Windows adapters (replaces the six C# helpers)
crates/rwu/                the binary: wiring, HTTP, MQTT, updater, installer, tray process
ui/                        NSH TSX app for the popup, plus its tests
tests/fixtures/            golden JSON produced by the TypeScript code (see "Testing")
```

`rwu-core` defines a trait for every side effect: audio endpoints, Matrix (VBAN), MQTT, processes,
clipboard, foreground window, wallpaper, Discord IPC, clock, file store. `rwu-windows`
implements them for real. Tests implement them as fakes. This boundary is the reason for the split.

Runtime: one tokio runtime for the service. Message-loop work (clipboard listener, WinEvent hook,
taskbar strip) runs on dedicated STA threads, the same as the C# helpers do now.

Dependencies to confirm in phase 0, with current docs: `tokio`, `axum` (HTTP + WebSocket),
`rumqttc` (MQTT client), `rumqttd` (MQTT broker, dev-only, for tests), `serde`/`serde_json`,
`windows` (Win32, COM, WinRT toasts), `reqwest` (tray to service, Discord OAuth), `image` (wallpaper
crops), and the NSH crates.

Tests for dropped code are not ported: `photoshopUxpLink.test.ts`, and the brush-refresh case in
`panelContextService.test.ts`.

## Testing strategy

Five layers. Layers 1 to 3 run on every `cargo test`. Layer 4 runs on the real machine on demand.
Layer 5 is the cutover gate.

### 1. Ported unit tests (the existing spec)

Port all 22 `*.test.ts` files to Rust before the module they cover. A module is done when its ported
tests pass. The TypeScript tests already fake their dependencies, so they translate directly:

| TypeScript technique | Rust equivalent |
|---|---|
| injected `delay`/`sleep`, `mock.timers` | `tokio::time::pause()` and `advance()` |
| `FakeMqttClient`, `FakeMatrixClient`, stub watchers | fakes of the `rwu-core` traits |
| `MemoryStateStore` | in-memory file store |
| event-log assertions (`vrChatRecoveryService.test.ts`) | the same event log, asserted in order |

`dictationMuteService.test.ts` writes the real `%APPDATA%` state file today. The Rust version uses a
temp directory.

### 2. Differential golden fixtures (TypeScript is the oracle)

Add one script, `scripts/exportFixtures.ts`, that calls the current TypeScript functions over a
table of inputs and writes their outputs to `tests/fixtures/*.json`. Rust tests load the same inputs
and assert equal outputs. Run the script once on the `ts-final` tag and commit the JSON.

Cover every pure function where a byte-level difference breaks a client:

- Config: `loadConfig` merge rules, legacy `hardRecovery` copy, legacy mode-id renames, defaults
  file. This module has no tests today.
- MQTT: every discovery payload, topic names, `channelSlug`, every `/set` payload parser (valid and
  invalid inputs), the state payloads.
- HTTP: response shapes for every GET route, from the route handlers with fake services.
- Matrix: VBAN-TEXT packet bytes, every command string the services send, slot recovery plans.
- Discord IPC frame encoding and decoding.
- Clipboard link rewrites, Handy log markers, channel mapper dB taper, volume policies, MME 31-character
  name matching, wallpaper request validation, installer script strings.

### 3. Black-box tests of the binary

`crates/rwu/tests/` starts the real binary with `--fake-os` (fake `rwu-windows` adapters) and a temp
`%APPDATA%`, plus:

- an in-process `rumqttd` broker,
- a fake Matrix that answers VBAN-TEXT on localhost UDP and keeps slot and point state,
- an HTTP and WebSocket client.

Required scenarios, each from a known regression or an untested area:

1. Startup order: MQTT publishes discovery, then `availability=online`, then state, then the recovery
   status.
2. Retained replay: a retained `audio/mode/set` is applied on reconnect; a retained button press is
   ignored; `homeassistant/status=online` republishes everything.
3. Single instance: a second start exits quietly; a stale lock with a dead PID is replaced.
4. Manual exit: tray exit code 42 writes `manual-exit.json`; a non-manual start before reboot stays
   exited; `--manual` clears it.
5. Shutdown: a dictation mute set by the service is undone on stop.
6. Every HTTP route and both audio WebSockets, compared with the fixtures from layer 2.
7. `/panel/ws` rejects a bad token on open and on each message.
8. Tray child: killed when the service exits; restarted 1 s after it crashes.

### 4. Real-machine adapter tests

`#[ignore]` tests in `rwu-windows`, run with `cargo test -p rwu-windows -- --ignored` on shirakami:

- Read-only by default: enumerate audio endpoints and sessions, list monitors, read the foreground
  window, query processes, read Bluetooth battery.
- Writing tests need `RWU_ALLOW_WRITE=1`: clipboard round trip, set and restore a default device,
  apply and restore a wallpaper, per-app routing on a test process.

Each writing test restores the previous state, so a run leaves the machine as it was.

### 5. UI tests

- Taskbar strip: the renderer is a pure function from strip state to an RGBA bitmap. Golden-image
  tests compare it with a small tolerance, in light and dark theme.
- Popup: `nsh test` headless tests for each view, with the Rust exports backed by a fake service.
  They press controls and assert text and the calls made. NSH tests cannot click the notification
  area, but the strip is ours, so that gap does not apply.

### 6. Shadow run (cutover gate)

Before cutover, run the Rust service next to the TypeScript one for at least 2 days of normal use,
with `--shadow`:

- It uses a different MQTT client id, subscribes to the same topics, and publishes nothing.
- Every adapter that changes state is replaced by a recorder that logs the intended action.
- No HTTP listener, no tray, no updater.

A script compares the Rust intended actions with the TypeScript service log for the same events:
mode and mic switches, Matrix commands, VR recovery steps, Discord mutes, clipboard rewrites. Every
difference is either fixed or written down as intended.

## Phases

| # | Phase | Effort | Gate |
|---|---|---|---|
| 0 | Prep | 0.5 day | Tag `ts-final`. Write `scripts/exportFixtures.ts` and commit the fixtures. Install the Rust toolchain (NSH needs 1.97) and the `nsh` CLI. Check whether the NSH crates are on crates.io or need a git dependency. Confirm the crate choices above. |
| 1 | Skeleton and infrastructure | 1.5 days | Workspace builds. Config load, merge and migration pass the fixtures. Logger keeps the same paths, JSON-lines format, 10 MB cap and 7-day prune. Single instance, manual exit, paths, WinRT toasts with app id `Raphiiko.RaphiiWinUtils`. |
| 2 | Pure logic | 2.5 days | All layer 2 fixtures pass. |
| 3 | Windows adapters | 3.5 days | Layer 4 tests pass. Covers: WASAPI endpoints and volume events, `IPolicyConfig`, per-app `AudioPolicyConfig` (Windows 10 21H2+), app icons, clipboard listener, WinEvent foreground hook and `SendInput`, `IDesktopWallpaper` and display names, image crops with EXIF orientation, process queries and kills. |
| 4 | Services | 6 days | All ported unit tests pass. Order: matrix and channel volume, audio mode, slot recovery, MQTT sync, VR recovery, dictation mute, Qwen guard, clipboard, panel context, wallpaper. |
| 5 | HTTP and WebSocket API | 1.5 days | Layer 3 scenarios pass. |
| 6 | Deploy path | 2 days | Updater: `git fetch`, `cargo build --release` into a kept `source\target` for incremental builds, stage, swap through `apply-update.ps1`, same log lines (`Update handoff complete`). Installer: logon task with the 1-minute watchdog trigger, VR cleanup task, Start-menu shortcut that runs the exe with `manual` (the VBS launcher goes away), pre-push hook unchanged. Raise the build timeout: a release build is slower than `npm run build:all`. |
| 7 | Tray | 5 days | Strip: layered child window of `Shell_TrayWnd`, Explorer restart recovery, hover, right-click Exit (exit code 42), Bluetooth battery via cfgmgr32, `djimic status --json`. Popup: NSH window with the four views, anchored bottom right, hides on blur. Layer 5 tests pass. |
| 8 | Shadow run and cutover | 2 to 3 days elapsed | Shadow diff is clean. Then cut over (below). |
| 9 | Cleanup | 0.5 day | After 1 week stable: remove `src/`, `helpers/`, `package.json`, Node and .NET build steps. Update `README.md` and `AGENTS.md`. |

Total: about 25 working days.

## Cutover

1. Write down the current audio mode, mic and channel volumes. A restart replays retained MQTT audio
   state, so restore them after the switch if they changed.
2. Stop the TypeScript service through the tray Exit item.
3. Run the Rust installer once from the new build. It replaces the scheduled task action and the
   Start-menu shortcut, and writes `.deployed-revision`.
4. Push `main`. Check the normal Git deploy as `AGENTS.md` describes: `Update handoff complete` in the
   update log, `.deployed-revision` equals `origin/main`, the task is running.
5. Check by hand: tray strip shows mode and mic, popup opens, Home Assistant entities are online,
   a mode switch works, `/qwen/load-permission` answers.

Rollback: the Rust updater cannot build the TypeScript tree. To roll back, check out `ts-final` and
run `npm run install:local`, which re-registers the TypeScript task and launcher.

## Open questions

- **NSH data flow from service threads.** NSH's docs show Rust pushing state to TSX through returned
  `Signal<T>` values, but not from a non-NSH thread. The tray process gets its data over HTTP and
  WebSocket from the service, so check in phase 7 that a tokio task can set an NSH signal.
- **NSH maturity.** NSH is at 0.10.x with breaking changes between minor versions. Pin an exact
  version.
