# RaphiiWinUtils

Personal Windows glue service for local audio/control/clipboard workflows.

The first workflow mirrors Windows endpoint volume/mute state from renamed VBMatrix playback devices into VB-Audio Matrix Coconut preset patch gain/mute values.
Volume/mute changes are event-driven; `audio.endpointResyncMs` controls only the slow fallback endpoint rediscovery snapshot.

The clipboard workflow listens for text clipboard changes and rewrites social links to embed-friendly alternate frontends:

- `x.com` / `twitter.com` status links -> `fixvx.com`
- `tiktok.com` / `vm.tiktok.com` links -> `tnktok.com`
- `bsky.app` links -> `bskx.app`
- `reddit.com` links -> `rxddit.com`
- `instagram.com` post/reel/tv links -> `kkinstagram.com`
- `pixiv.net` artwork links -> `phixiv.net`

## Dictation Mute

While the Handy dictation app is listening, the service mutes the Discord microphone and unmutes it
again when dictation stops or is cancelled. A mute you set yourself is left alone: the service reads
the mute state at dictation start and only restores what it changed. It does nothing while you sit
in no voice channel.

The unmute waits `dictationMute.unmuteDelayMs` (1s), because Handy plays its stop chime after the
recording ends and the microphone picks it up. A dictation that starts inside that window keeps the
mute instead of toggling it.

Handy has no event API, so the service tails Handy's own log at
`%LOCALAPPDATA%\com.pais.handy\logs\handy.log`. The start marker exists only while Handy's log level
is `debug`, so leave that setting on. Handy keeps the file open and Windows raises no change
notification for a writer that holds its handle, so the file size is polled every
`dictationMute.pollMs` instead.

Discord is controlled over its local RPC pipe, which needs a Discord application:

1. Create an app at <https://discord.com/developers/applications>. The owner is whitelisted for RPC
   automatically.
2. Add `http://localhost` as an OAuth2 redirect URI.
3. Put the client id and secret under `dictationMute.discord` in
   `%APPDATA%\RaphiiWinUtils\config.json`.

The service asks for consent by itself whenever it has no usable token, so all you ever do is accept
the prompt Discord shows. The refresh token is stored in
`%APPDATA%\RaphiiWinUtils\discord-tokens.json` and renewed on every connect. A dismissed prompt is
not repeated for five minutes.

The Audio view of the tray popup carries the on/off toggle, which survives a service restart.
A dictation can run for any length. If a stop event is ever missed, the mute stays on until the
service stops or you unmute Discord yourself.

Discord allows one RPC voice-settings controller at a time, so this can conflict with other tools
that set voice settings over RPC.

## Qwen VR Guard

The local Qwen model (`%USERPROFILE%\qwen4-local`, served by llama-swap on port 9292) may only be
loaded while neither VRChat nor SteamVR is running. `scripts\start-model.ps1` in that folder runs for
every load and asks `GET /qwen/load-permission` first. It refuses the load unless the answer is
`"allowed": true`, so Qwen also cannot load while RaphiiWinUtils is stopped or the process check fails.

Every 2 seconds the service also stops any program that runs from `qwen4-local\bin\llama.cpp` while
VRChat or SteamVR is running. That unloads a model that was loaded before VR started.

Idle unload (`ttl` in `config.yaml`) and the free-VRAM minimum (`minFreeMiB` in `settings.json`) belong
to the `qwen4-local` folder. Models loaded by other programs, such as LM Studio, are not covered.

## Layout

Three Rust programs run on this PC:

- `crates/rwu` is the service, `RaphiiWinUtils.exe`. `src/service.rs` starts and stops every part.
- `crates/tray` is `RaphiiWinUtilsTray.exe`: the taskbar strip, the tray icon and the popup. The popup
  is written in TSX under `ui/` and runs on [NSH](https://nsh.dev/). The service starts this program
  and restarts it when it crashes. It uses the local control API like any other client.
- `crates/overlay` is `RaphiiWinUtilsOverlay.exe`: the doorbell card in SteamVR. The service runs it
  only while SteamVR runs. Its UI is TSX too, drawn by
  [raphii-nsh](https://github.com/Raphiiko/raphii-nsh) and
  [raphii-gpui-ce](https://github.com/Raphiiko/raphii-gpui-ce).

`crates/rwu/assets/default-config.json` holds every setting with its default.

No secrets or machine-specific runtime config are stored in this repo. Values in
`%APPDATA%\RaphiiWinUtils\config.json` override the defaults, so that file only needs what differs.

## Development

```powershell
cargo test
cargo clippy --all-targets
```

`cargo test` replaces Windows audio, Matrix, the MQTT broker and Discord with fakes, so it is safe while
the installed service runs. The tests marked `ignored` touch the real PC. Run those by name.

## Install Locally

```powershell
cargo run -p rwu -- install
```

This builds the checkout and replaces the installation in `C:\Tools\RaphiiWinUtils`.

It also:

- registers a hidden logon scheduled task that starts the app, and starts it again within a minute when it died
- registers the Windows notification identity
- installs a local `pre-push` Git hook that starts a background watcher; Git has no native `post-push` hook, so the watcher waits for `git push` to exit before asking the running app to check for updates

Use `install` for the first installation or deliberate temporary testing only. Normal deployment is:

1. Commit and push `main`.
2. Let the pre-push watcher request one update check.
3. Wait for `Update handoff complete` in `%APPDATA%\RaphiiWinUtils\logs\update-YYYY-MM-DD.log`.

Do not manually copy files or run `install` while that handoff is still running. The updater builds at
idle priority, so that can take many minutes while the PC is busy, before it stops the installed process, copies the build, writes the deployed revision,
and starts the replacement.

## Tray

Click the strip on the taskbar or the tray icon to open the popup: a home page, the audio modes, mics,
volumes and app routing, and the wallpaper manager below. **Exit** in the tray menu keeps the service
closed until the next boot. The Start menu shortcut starts it again.

## Wallpaper Manager

The wallpaper view of the popup renders the real monitor layout (positions and
native resolutions straight from the shell's `IDesktopWallpaper`), lets you pick a library image per
monitor, crop it in that monitor's aspect ratio, and apply.

Applying pre-crops each image to its monitor's native resolution and sets it once through the
Windows API. Nothing renders or loops afterwards. Crops are content-addressed in a cache directory,
so re-applying the same preset reuses the existing files and is a no-op on disk.

Files live outside the repo:

```text
%APPDATA%\RaphiiWinUtils\wallpapers\library\    uploaded images
%APPDATA%\RaphiiWinUtils\wallpapers\cache\      cropped per-monitor output
%APPDATA%\RaphiiWinUtils\wallpapers\presets.json
%APPDATA%\RaphiiWinUtils\wallpapers\current.json
```

Every successful apply records what landed in `current.json`, and the popup opens on it. It
shows the configuration that is actually on the desktop, crops included, without needing a saved
preset. Only monitors whose apply succeeded are recorded, and assignments whose monitor or image has
since disappeared are dropped on load rather than shown as set.

A preset stores monitor device paths; assignments for monitors that are not currently connected are
reported and skipped rather than failing the apply.

Each monitor is listed with its EDID name and connector (from `QueryDisplayConfig`), because several
identical panels legitimately report the same name. A daisy-chained monitor can show up as a second
fully active display with its own desktop area. Windows reports it as real, so it cannot be detected
and dropped. Use **Hide** on that row instead; the choice persists in
`%APPDATA%\RaphiiWinUtils\wallpapers\hidden-monitors.json` and hidden monitors are skipped on apply
even if an old preset still targets them.

## Local Control API

The app exposes a localhost-only API:

```text
GET  http://127.0.0.1:17642/health
POST http://127.0.0.1:17642/update/check
GET  http://127.0.0.1:17642/audio/modes
POST http://127.0.0.1:17642/audio/modes/:id
GET  http://127.0.0.1:17642/audio/volumes
POST http://127.0.0.1:17642/audio/volumes/:name
GET  http://127.0.0.1:17642/qwen/load-permission
GET  http://127.0.0.1:17642/dictation-mute
POST http://127.0.0.1:17642/dictation-mute                      { "enabled": true }
GET  http://127.0.0.1:17642/api/wallpaper/monitors
PUT  http://127.0.0.1:17642/api/wallpaper/hidden
GET  http://127.0.0.1:17642/api/wallpaper/library
GET  http://127.0.0.1:17642/api/wallpaper/library/:file
POST http://127.0.0.1:17642/api/wallpaper/library?name=<file>   raw image bytes
GET  http://127.0.0.1:17642/api/wallpaper/current
GET  http://127.0.0.1:17642/api/wallpaper/presets
PUT  http://127.0.0.1:17642/api/wallpaper/presets/:name
POST http://127.0.0.1:17642/api/wallpaper/apply
```

The `POST /update/check` route queues one self-update check. If a check is already running it returns `409` and leaves the running check alone.
The volume endpoint expects `{ "volumePercent": 0..100 }`, `{ "muted": true }` or both, and remains
localhost-only. A volume without `muted` leaves the mute as it is. The popup sends `"muted": false` with
every volume, so moving a slider unmutes the channel.

## Desk Panel Context

The kipfel desk panel shows a card of controls for whichever application holds the foreground here.
The service reports that application over a WebSocket on its own port, and accepts control presses
back on the same socket:

```text
ws://<host>:17643/panel/ws?token=<panelContext.token>
```

This is a separate listener from the control API on purpose. The control API has no auth and stays on
`127.0.0.1`; only this socket is reachable off-box, and only with the token.

The socket sends a snapshot on connect and on every change:

```json
{ "type": "context", "app": "blender", "title": "kipfel.blend", "photoshop": null }
```

`app` is `null` whenever the foreground application is not in `panelContext.apps`, so the panel shows
no card. It accepts one message shape back:

```json
{ "type": "command", "app": "blender", "command": "save" }
```

Commands are dropped, with a warning, when the named app no longer holds the foreground. A keystroke
sent then would land in whatever took over.

Configure it under `panelContext` in `%APPDATA%\RaphiiWinUtils\config.json`:

- `token` gates the socket. The service refuses to listen while it is empty.
- `apps` maps a lowercased process name without the extension to the app id the panel knows, so
  adding an application is the whole opt-in.
- `hotkeys` is keyed `"<appId>.<command>"` and holds a key combination to send to the focused window,
  e.g. `"ctrl+shift+m"`.

## Doorbell in VR

When someone rings or stands at the door, a card with the live camera appears in front of the headset.
It follows the head smoothly without being attached to it, and stands still while a controller points
at it. It tilts with the head, so it is upright when you lie down too. Pull the trigger on **Dismiss** to
close it.

- Home Assistant publishes `ring`, `person` or `hide` to `raphiiwinutils/shirakami/vr/doorbell/set`,
  not retained and with QoS 0, so an old visit never shows up later. The card also closes by itself
  after five minutes.
- The PC opens the camera only while the card is up, from the go2rtc server that keeps it running for
  the home panels. It opens two streams at once: `quickStream` has a keyframe every second and shows
  first, `sharpStream` has more detail and takes over within five seconds. The GPU decodes both.
- The video, the UI and the pointers are drawn into one overlay texture.
- The `doorbell` section of the config holds the server and the stream names.

Without SteamVR, this saves frames of a whole visit with the real camera:

```powershell
$env:OVERLAY_PREVIEW_DIR = "$env:TEMP"
cargo test -p rwu-overlay preview -- --ignored
```

## Home Assistant VR Recovery

When MQTT is enabled, the discovered **Shirakami** device exposes two mutually exclusive buttons:

- **Start VRChat** cleanly restarts the VR stack and launches VRChat normally.
- **SteamVR soft recovery** force-quits VRChat, OyasumiVR, SteamVR, and Steam, starts them again,
  then rejoins the latest VRChat instance found in `output_log_*.txt`. Restarting Steam closes any
  Steam dialog that would otherwise wait for someone at the desk.

Hard recovery is owned by Home Assistant and is deliberately requested over MQTT with an owner-created
operation ID; it records that instance, force-stops the VR stack, and requests `shutdown.exe /r /f /t 0`.
The forced reboot does not wait for Windows' application-close prompt.

All three routes go through one shared coordinator, which runs one operation at a time. A request with
a new operation ID aborts the running operation and replaces it, so a stuck recovery never blocks the
next one. The only exception is a hard recovery that has already commanded the reboot. Duplicate MQTT
delivery of the same operation ID cannot start a second recovery. SteamVR is launched through
Steam app `250820`, OyasumiVR through `2538150`, and VRChat through `438100`; launching through Steam
preserves any Steam launch options such as CPU affinity.

Hard recovery needs Windows autologin because Steam, SteamVR, and VRChat must run in the interactive
desktop session. After Windows logs in and RaphiiWinUtils reconnects to MQTT, Home Assistant resumes
the original operation. RaphiiWinUtils then waits for the desktop settling period, a verified
VBAN-TEXT reply from Matrix Coconut, Steam, SteamVR, OyasumiVR, and finally VRChat. Matrix and
desktop waits are configured under `hardRecovery`; VR-stack readiness and retry budgets are under
`vrStackStartup`.

The retained `raphiiwinutils/shirakami/vr/recovery/status` topic contains JSON with an operation ID,
phase, timestamps, attempt count, captured instance ID, and failure reason. It is also exposed as the
**VR recovery status** MQTT sensor. The local hard-recovery journal is stored at:

```text
%APPDATA%\RaphiiWinUtils\hard-recovery-status.json
```

The recovery owner must resume only the operation it observed by publishing this non-retained command
after RWU returns online:

```json
topic: raphiiwinutils/shirakami/vr/recovery/hard/resume/set
payload: { "operationId": "<status.operationId>" }
```

To begin a hard recovery, publish a non-retained JSON request. RWU persists and confirms this same
operation ID on the status topic before it asks Windows to reboot:

```json
topic: raphiiwinutils/shirakami/vr/recovery/hard/set
payload: { "operationId": "<new UUID generated and retained by Home Assistant>" }
```

If the owner observes that reboot never happened or the PC did not return by its deadline, it should
end the operation explicitly instead of leaving the coordinator locked:

```json
topic: raphiiwinutils/shirakami/vr/recovery/hard/cancel/set
payload: { "operationId": "<status.operationId>", "reason": "PC did not return after reboot" }
```

These control commands must never be retained. Terminal phases are `completed`,
`completed-with-warning`, and `failed-needs-attention`; no automatic second reboot is issued.

## Home Assistant Audio Control

Home Assistant can be the durable control plane for audio modes and the System, Browser, Voice,
Game, and Music volumes. This works even when the PC or this app is unavailable: Home Assistant
uses MQTT discovery. Home Assistant receives native controls without a long-lived Home Assistant
token, while the PC remains the authority for its actual Windows audio state. The service only
reports an audio mode as current after Matrix output, volume policies, and microphone routing have
all verified successfully.

1. Create a dedicated Mosquitto username/password for this PC.
2. Configure the generated `%APPDATA%\RaphiiWinUtils\config.json`. Do not commit the password.

```json
{
  "mqtt": {
    "enabled": true,
    "host": "homeassistant.local",
    "port": 1883,
    "username": "shirakami",
    "password": "your-broker-password",
    "clientId": "raphii-win-utils-shirakami",
    "baseTopic": "raphiiwinutils/shirakami",
    "discoveryPrefix": "homeassistant",
    "reconnectDelayMs": 5000
  }
}
```

The app does not expose its control API to the network. MQTT command topics are retained by Home
Assistant, while confirmed mode and volume states are retained by the broker and also saved locally
on the PC. The client reconnects automatically after either side restarts, republishes discovery and
the latest known state, and reapplies a retained command when it reconnects. Local Stream Deck changes
and direct Windows virtual-device volume changes are published back to the same Home Assistant controls.

The MQTT-discovered **Shirakami** device contains the audio-mode select, five volume sliders, and
availability status. Add those entities to any dashboard; no YAML helpers or REST token are needed.

Its VR controls restart the VR stack, recover the most recently joined instance, or request the
durable hard-recovery workflow. Configure Steam app IDs and shutdown waits under
`vrChatRecovery`, shared VR-stack readiness and retry windows under `vrStackStartup`, and
post-reboot Matrix/desktop waits under `hardRecovery`.

## Audio Mode Volume Policies

Before switching the Matrix output, every configured Windows audio channel is capped at
`audioModes.defaultChannelVolumeCapPercent`. Endpoints already below the cap are left unchanged, and
endpoint mute state is never modified.

Modes can define `channelVolumeOverrides` by audio channel name. Overrides run only after the output
switch is verified. The default `beyond` mode sets `Game` to 100% after selecting the Bigscreen
Beyond output.

## Matrix Requirements

In VB-Audio Matrix Coconut:

- Enable VBAN.
- Enable the incoming VBAN-TEXT stream named `Command1`.
- Keep Matrix running while this service runs.

Audio mode output changes are verified against the selected Matrix slot. If Matrix has not yet
discovered a newly connected Windows output, the service restarts the Matrix audio engine and retries
the assignment. `audioModes.outputRetryCount` limits the total assignment attempts.

The default mapping expects these Windows playback endpoint names:

```text
System Audio
Browser Audio
Voice Audio
Music Audio
Game Audio
```

Each endpoint maps to `PresetPatch[1]` through `PresetPatch[5]`.
