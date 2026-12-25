//! Windows Core Audio: endpoints and their volumes, the locked default devices and per-app routing.

mod apps;

use std::{
    collections::HashSet,
    ffi::c_void,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot};
use windows::Win32::{
    Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    Foundation::PROPERTYKEY,
    Media::Audio::{
        AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
        Endpoints::{
            IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
        },
        IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
        MMDeviceEnumerator, eCapture, eCommunications, eConsole, eMultimedia, eRender,
    },
    System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ},
};
use windows_core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, implement, interface};

use crate::{
    config::LockedDefaultDevicesConfig,
    logger::Logger,
    types::{AppSession, AudioEvent, Endpoint, PolicyMode, VolumePolicy, WindowsAudio},
};

const DEVICE_CHANGE_DEBOUNCE: Duration = Duration::from_millis(500);
const RESTART_DELAY: Duration = Duration::from_secs(1);
const MIN_RESYNC: Duration = Duration::from_secs(5);
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// Bounds the threads a driver that never answers can hold.
const MAX_REQUEST_THREADS: usize = 8;

pub struct AudioSystem {
    resync: Duration,
    locked: Vec<LockedDefault>,
    log: Logger,
    watcher: Mutex<Option<std_mpsc::Sender<Signal>>>,
    request_threads: Arc<Semaphore>,
    /// Volume writes land in the order they were asked for.
    volume_turn: tokio::sync::Mutex<()>,
    /// Lowercased paths of the last app list, the only files icons are read from.
    known_apps: Mutex<HashSet<String>>,
}

enum Signal {
    DeviceChanged,
    Stop,
}

#[derive(Clone, PartialEq, Debug)]
struct LockedDefault {
    flow: EDataFlow,
    role: ERole,
    device_name: String,
}

impl AudioSystem {
    pub fn new(resync: Duration, locked: LockedDefaultDevicesConfig, log: Logger) -> Arc<Self> {
        let log = log.child("audio");
        // Every thread here then works in the multithreaded apartment without its own setup.
        if let Err(error) = windows_core::init_mta() {
            log.error(
                "Could not start COM for audio",
                json!({"error": error.to_string()}),
            );
        }
        Arc::new(Self {
            resync: resync.max(MIN_RESYNC),
            locked: locked_default_roles(locked),
            log,
            watcher: Mutex::default(),
            request_threads: Arc::new(Semaphore::new(MAX_REQUEST_THREADS)),
            volume_turn: tokio::sync::Mutex::default(),
            known_apps: Mutex::default(),
        })
    }

    /// Runs a blocking Core Audio job on its own thread.
    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.request_threads.clone().acquire_owned().await?;
        let (reply, result) = oneshot::channel();
        thread::Builder::new()
            .name("audio-request".into())
            .spawn(move || {
                let _permit = permit;
                let _ = reply.send(job());
            })?;
        result.await.context("The audio request crashed")?
    }
}

async fn limited<T>(what: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(REQUEST_LIMIT, work)
        .await
        .map_err(|_| anyhow!("Audio {what} request timed out"))?
}

#[async_trait]
impl WindowsAudio for AudioSystem {
    fn watch(&self, events: mpsc::UnboundedSender<AudioEvent>) -> Result<()> {
        self.stop();
        let (sender, signals) = std_mpsc::channel();
        let mut watcher = Watcher {
            resync: self.resync,
            locked: self.locked.clone(),
            missing: HashSet::new(),
            log: self.log.clone(),
            events,
        };
        let notify = sender.clone();
        thread::Builder::new()
            .name("audio-watcher".into())
            .spawn(move || {
                while let Err(error) = watcher.run(&notify, &signals) {
                    watcher.log.warn(
                        "Audio endpoint watcher stopped; restarting",
                        json!({"error": format!("{error:#}")}),
                    );
                    thread::sleep(RESTART_DELAY);
                }
            })?;
        *self.watcher.lock().unwrap() = Some(sender);
        Ok(())
    }

    fn stop(&self) {
        if let Some(watcher) = self.watcher.lock().unwrap().take() {
            let _ = watcher.send(Signal::Stop);
        }
    }

    async fn apply_volume(&self, policies: Vec<VolumePolicy>) -> Result<()> {
        if policies.is_empty() {
            return Ok(());
        }
        let log = self.log.clone();
        limited("volume", async {
            let _turn = self.volume_turn.lock().await;
            self.run(move || apply_policies(&policies, &log)).await
        })
        .await
    }

    async fn list_apps(&self) -> Result<Vec<AppSession>> {
        let apps = limited("app list", self.run(apps::list)).await?;
        *self.known_apps.lock().unwrap() = apps.iter().map(|app| app.path.to_lowercase()).collect();
        Ok(apps)
    }

    async fn set_app_endpoint(&self, path: &str, endpoint_id: Option<&str>) -> Result<()> {
        let path = path.to_owned();
        let endpoint_id = endpoint_id.map(str::to_owned);
        limited(
            "app output",
            self.run(move || apps::set_endpoint(&path, endpoint_id.as_deref())),
        )
        .await
    }

    async fn app_icon(&self, path: &str) -> Result<Option<Vec<u8>>> {
        if !self
            .known_apps
            .lock()
            .unwrap()
            .contains(&path.to_lowercase())
        {
            bail!("Unknown app: {path}");
        }
        let path = path.to_owned();
        limited("app icon", self.run(move || apps::icon_png(&path))).await
    }
}

/// Windows' "default device" is the Console and Multimedia roles together.
fn locked_default_roles(devices: LockedDefaultDevicesConfig) -> Vec<LockedDefault> {
    [
        (eRender, eConsole, &devices.playback),
        (eRender, eMultimedia, &devices.playback),
        (eRender, eCommunications, &devices.communications_playback),
        (eCapture, eConsole, &devices.recording),
        (eCapture, eMultimedia, &devices.recording),
        (eCapture, eCommunications, &devices.communications_recording),
    ]
    .into_iter()
    .filter(|(_, _, name)| !name.is_empty())
    .map(|(flow, role, name)| LockedDefault {
        flow,
        role,
        device_name: name.clone(),
    })
    .collect()
}

// ---- Watching ----

struct Watcher {
    resync: Duration,
    locked: Vec<LockedDefault>,
    /// Locked devices already reported as absent.
    missing: HashSet<String>,
    log: Logger,
    events: mpsc::UnboundedSender<AudioEvent>,
}

impl Watcher {
    /// Returns `Ok` when told to stop.
    fn run(
        &mut self,
        notify: &std_mpsc::Sender<Signal>,
        signals: &std_mpsc::Receiver<Signal>,
    ) -> Result<()> {
        let enumerator = enumerator()?;
        let _registration = DeviceRegistration::new(&enumerator, notify.clone())?;
        self.log.info("Audio endpoint watcher ready", Value::Null);

        let mut _subscriptions = Vec::new();
        let mut resync_at = Instant::now();
        let mut next = resync_at;
        loop {
            match signals.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(Signal::DeviceChanged) => {
                    next = resync_at.min(Instant::now() + DEVICE_CHANGE_DEBOUNCE);
                }
                Ok(Signal::Stop) | Err(std_mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    self.enforce_locked_defaults(&enumerator);
                    let endpoints;
                    (endpoints, _subscriptions) = self.snapshot(&enumerator)?;
                    let _ = self.events.send(AudioEvent::Snapshot(endpoints));
                    resync_at = Instant::now() + self.resync;
                    next = resync_at;
                }
            }
        }
    }

    /// Subscribes to each endpoint before reading its volume, so no change falls in between.
    fn snapshot(
        &self,
        enumerator: &IMMDeviceEnumerator,
    ) -> Result<(Vec<Endpoint>, Vec<VolumeSubscription>)> {
        let mut endpoints = Vec::new();
        let mut subscriptions = Vec::new();
        for flow in [eRender, eCapture] {
            for device in active_devices(enumerator, flow)? {
                let read = || -> Result<_> {
                    let name = device_name(&device)?;
                    let volume = volume_control(&device)?;
                    let mut endpoint = Endpoint {
                        id: device_id(&device)?,
                        name,
                        is_render: flow == eRender,
                        volume_scalar: 0.0,
                        volume_percent: 0,
                        muted: false,
                    };
                    let subscription = VolumeSubscription::new(
                        volume.clone(),
                        endpoint.clone(),
                        self.events.clone(),
                    )?;
                    let (scalar, muted) =
                        unsafe { (volume.GetMasterVolumeLevelScalar()?, volume.GetMute()?) };
                    set_level(&mut endpoint, scalar, muted.as_bool());
                    Ok((endpoint, subscription))
                };
                match read() {
                    Ok((endpoint, subscription)) => {
                        endpoints.push(endpoint);
                        subscriptions.push(subscription);
                    }
                    Err(error) => self.log.warn(
                        "Could not read an audio endpoint",
                        json!({"error": format!("{error:#}")}),
                    ),
                }
            }
        }
        endpoints.sort_by_key(|endpoint| endpoint.name.to_lowercase());
        Ok((endpoints, subscriptions))
    }

    fn enforce_locked_defaults(&mut self, enumerator: &IMMDeviceEnumerator) {
        for locked in self.locked.clone() {
            let name = &locked.device_name;
            match enforce_locked_default(enumerator, &locked) {
                Ok(LockOutcome::Unchanged) => {
                    self.missing.remove(name);
                }
                Ok(LockOutcome::Missing) => {
                    if self.missing.insert(name.clone()) {
                        self.log
                            .warn("Locked default device not found", json!({"device": name}));
                    }
                }
                Ok(LockOutcome::Reset { from }) => {
                    self.missing.remove(name);
                    let role = ["Console", "Multimedia", "Communications"][locked.role.0 as usize];
                    self.log.info(
                        "Windows default device changed; set it back",
                        json!({
                            "flow": if locked.flow == eRender { "Render" } else { "Capture" },
                            "role": role,
                            "from": from,
                            "to": name,
                        }),
                    );
                }
                Err(error) => self.log.warn(
                    "Could not lock default device",
                    json!({"device": name, "error": format!("{error:#}")}),
                ),
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum LockOutcome {
    Unchanged,
    Missing,
    Reset { from: Option<String> },
}

fn enforce_locked_default(
    enumerator: &IMMDeviceEnumerator,
    locked: &LockedDefault,
) -> Result<LockOutcome> {
    let wanted = locked.device_name.to_lowercase();
    // An error means Windows has no default for this role yet.
    let from = match unsafe { enumerator.GetDefaultAudioEndpoint(locked.flow, locked.role) } {
        Ok(device) => Some(device_name(&device)?),
        Err(_) => None,
    };
    if from
        .as_ref()
        .is_some_and(|name| name.to_lowercase() == wanted)
    {
        return Ok(LockOutcome::Unchanged);
    }
    for device in active_devices(enumerator, locked.flow)? {
        if device_name(&device)?.to_lowercase() == wanted {
            set_default_endpoint(&device_id(&device)?, locked.role)?;
            return Ok(LockOutcome::Reset { from });
        }
    }
    Ok(LockOutcome::Missing)
}

struct DeviceRegistration(IMMDeviceEnumerator, IMMNotificationClient);

impl DeviceRegistration {
    fn new(enumerator: &IMMDeviceEnumerator, notify: std_mpsc::Sender<Signal>) -> Result<Self> {
        let client = DeviceNotifications(notify).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        Ok(Self(enumerator.clone(), client))
    }
}

impl Drop for DeviceRegistration {
    fn drop(&mut self) {
        let _ = unsafe { self.0.UnregisterEndpointNotificationCallback(&self.1) };
    }
}

#[implement(IMMNotificationClient)]
struct DeviceNotifications(std_mpsc::Sender<Signal>);

impl DeviceNotifications {
    fn changed(&self) -> windows_core::Result<()> {
        let _ = self.0.send(Signal::DeviceChanged);
        Ok(())
    }
}

impl IMMNotificationClient_Impl for DeviceNotifications_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows_core::Result<()> {
        self.changed()
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.changed()
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.changed()
    }
    fn OnDefaultDeviceChanged(
        &self,
        _: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows_core::Result<()> {
        self.changed()
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows_core::Result<()> {
        self.changed()
    }
}

struct VolumeSubscription(IAudioEndpointVolume, IAudioEndpointVolumeCallback);

impl VolumeSubscription {
    fn new(
        volume: IAudioEndpointVolume,
        endpoint: Endpoint,
        events: mpsc::UnboundedSender<AudioEvent>,
    ) -> Result<Self> {
        let callback = VolumeNotifications { endpoint, events }.into();
        unsafe { volume.RegisterControlChangeNotify(&callback)? };
        Ok(Self(volume, callback))
    }
}

impl Drop for VolumeSubscription {
    fn drop(&mut self) {
        let _ = unsafe { self.0.UnregisterControlChangeNotify(&self.1) };
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeNotifications {
    endpoint: Endpoint,
    events: mpsc::UnboundedSender<AudioEvent>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeNotifications_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows_core::Result<()> {
        if let Some(data) = unsafe { data.as_ref() } {
            let mut endpoint = self.endpoint.clone();
            set_level(&mut endpoint, data.fMasterVolume, data.bMuted.as_bool());
            let _ = self.events.send(AudioEvent::Endpoint(endpoint));
        }
        Ok(())
    }
}

fn set_level(endpoint: &mut Endpoint, scalar: f32, muted: bool) {
    endpoint.volume_scalar = scalar.into();
    endpoint.volume_percent = percent(scalar);
    endpoint.muted = muted;
}

fn percent(scalar: f32) -> u32 {
    (scalar * 100.0).round_ties_even() as u32
}

// ---- Volume policies ----

fn apply_policies(policies: &[VolumePolicy], log: &Logger) -> Result<()> {
    let enumerator = enumerator()?;
    let mut missing = Vec::new();
    for policy in policies {
        let devices = find_render_devices(&enumerator, policy)?;
        if devices.is_empty() {
            missing.push(policy.endpoint_name_contains.as_str());
        }
        for device in devices {
            let volume = volume_control(&device)?;
            let previous = unsafe { volume.GetMasterVolumeLevelScalar()? };
            let target = target_scalar(policy, previous);
            if let Some(target) = target {
                unsafe { volume.SetMasterVolumeLevelScalar(target, &GUID::zeroed())? };
            }
            if let Some(muted) = policy.muted {
                unsafe { volume.SetMute(muted, &GUID::zeroed())? };
            }
            // A policy with an id is one step of a volume slider, too frequent to log.
            if policy.endpoint_id.is_none() {
                log.info(
                    "Audio endpoint volume policy applied",
                    json!({
                        "name": device_name(&device)?,
                        "mode": match policy.mode {
                            PolicyMode::Cap => "cap",
                            PolicyMode::Set => "set",
                            PolicyMode::Keep => "keep",
                        },
                        "changed": target.is_some_and(|target| (target - previous).abs() > 0.0001),
                        "previousVolumePercent": percent(previous),
                        "targetVolumePercent": policy.volume_percent,
                    }),
                );
            }
        }
    }
    if !missing.is_empty() {
        bail!("Audio endpoints not found: {}", missing.join(", "));
    }
    Ok(())
}

/// The volume to write, or `None` when it stays as it is.
fn target_scalar(policy: &VolumePolicy, previous: f32) -> Option<f32> {
    let target = policy.volume_percent.min(100) as f32 / 100.0;
    let write = match policy.mode {
        PolicyMode::Cap => previous > target + 0.0001,
        PolicyMode::Set => true,
        PolicyMode::Keep => false,
    };
    write.then_some(target)
}

fn find_render_devices(
    enumerator: &IMMDeviceEnumerator,
    policy: &VolumePolicy,
) -> Result<Vec<IMMDevice>> {
    if let Some(id) = &policy.endpoint_id
        && let Ok(device) = unsafe { enumerator.GetDevice(&HSTRING::from(id)) }
        && unsafe { device.GetState() } == Ok(DEVICE_STATE_ACTIVE)
    {
        return Ok(vec![device]);
    }
    let wanted = policy.endpoint_name_contains.to_lowercase();
    let mut matches = Vec::new();
    for device in active_devices(enumerator, eRender)? {
        if device_name(&device)?.to_lowercase().contains(&wanted) {
            matches.push(device);
        }
    }
    Ok(matches)
}

// ---- Core Audio helpers ----

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("Could not open the Windows audio device list")
}

fn active_devices(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<Vec<IMMDevice>> {
    unsafe {
        let devices = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        (0..devices.GetCount()?)
            .map(|index| Ok(devices.Item(index)?))
            .collect()
    }
}

fn volume_control(device: &IMMDevice) -> Result<IAudioEndpointVolume> {
    Ok(unsafe { device.Activate(CLSCTX_ALL, None)? })
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(text?)
    }
}

fn device_name(device: &IMMDevice) -> Result<String> {
    unsafe {
        let properties = device.OpenPropertyStore(STGM_READ)?;
        Ok(properties.GetValue(&PKEY_Device_FriendlyName)?.to_string())
    }
}

/// Undocumented; Windows has no public way to change the default device. The Sound panel uses it.
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {}

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

fn set_default_endpoint(id: &str, role: ERole) -> Result<()> {
    type SetDefaultEndpoint = unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT;
    unsafe {
        let config: IPolicyConfig = CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
        let set: SetDefaultEndpoint = std::mem::transmute(vtable_slot(&config, 13));
        set(config.as_raw(), PCWSTR(HSTRING::from(id).as_ptr()), role).ok()?;
    }
    Ok(())
}

/// # Safety
/// The object's vtable must have more than `index` entries.
unsafe fn vtable_slot(object: &impl Interface, index: usize) -> *const c_void {
    unsafe { *(*object.as_raw().cast::<*const *const c_void>()).add(index) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: PolicyMode, volume_percent: u32) -> VolumePolicy {
        VolumePolicy {
            endpoint_name_contains: "no such endpoint".into(),
            endpoint_id: None,
            volume_percent,
            mode,
            muted: None,
        }
    }

    fn audio(locked: LockedDefaultDevicesConfig) -> Arc<AudioSystem> {
        AudioSystem::new(Duration::from_secs(60), locked, Logger::stderr())
    }

    async fn first_snapshot(audio: &AudioSystem) -> Vec<Endpoint> {
        let (events, mut received) = mpsc::unbounded_channel();
        audio.watch(events).unwrap();
        loop {
            if let AudioEvent::Snapshot(endpoints) = received.recv().await.unwrap() {
                audio.stop();
                return endpoints;
            }
        }
    }

    #[test]
    fn cap_never_raises_and_set_always_writes() {
        assert_eq!(target_scalar(&policy(PolicyMode::Cap, 50), 0.4), None);
        assert_eq!(target_scalar(&policy(PolicyMode::Cap, 50), 0.5), None);
        assert_eq!(target_scalar(&policy(PolicyMode::Cap, 50), 0.6), Some(0.5));
        assert_eq!(target_scalar(&policy(PolicyMode::Set, 50), 0.4), Some(0.5));
        assert_eq!(target_scalar(&policy(PolicyMode::Set, 900), 0.4), Some(1.0));
        assert_eq!(target_scalar(&policy(PolicyMode::Keep, 0), 0.4), None);
    }

    #[test]
    fn locks_console_and_multimedia_together_and_skips_empty_names() {
        let locked = locked_default_roles(LockedDefaultDevicesConfig {
            playback: "Speakers".into(),
            communications_recording: "Mic".into(),
            ..Default::default()
        });
        let roles: Vec<_> = locked
            .iter()
            .map(|lock| (lock.flow, lock.role, lock.device_name.as_str()))
            .collect();
        assert_eq!(
            roles,
            [
                (eRender, eConsole, "Speakers"),
                (eRender, eMultimedia, "Speakers"),
                (eCapture, eCommunications, "Mic"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_never_answers_times_out() {
        let audio = audio(Default::default());
        let (_keep, blocked) = std_mpsc::channel::<()>();
        let error = limited("test", audio.run(move || Ok(blocked.recv()?)))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Audio test request timed out");
        assert_eq!(
            audio.request_threads.available_permits(),
            MAX_REQUEST_THREADS - 1
        );
    }

    #[tokio::test]
    async fn names_the_missing_endpoints() {
        let error = audio(Default::default())
            .apply_volume(vec![policy(PolicyMode::Cap, 0)])
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Audio endpoints not found: no such endpoint"
        );
    }

    #[tokio::test]
    async fn icons_are_limited_to_listed_apps() {
        let error = audio(Default::default())
            .app_icon(r"C:\Windows\explorer.exe")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), r"Unknown app: C:\Windows\explorer.exe");
    }

    #[tokio::test]
    async fn reads_endpoints_and_recognises_the_current_default() {
        let audio = audio(Default::default());
        let endpoints = first_snapshot(&audio).await;
        for endpoint in &endpoints {
            println!("{endpoint:?}");
            assert!(!endpoint.name.is_empty() && endpoint.volume_percent <= 100);
        }

        let enumerator = enumerator().unwrap();
        for (flow, role) in [(eRender, eConsole), (eCapture, eCommunications)] {
            let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(flow, role) }) else {
                continue;
            };
            let device_name = device_name(&device).unwrap().to_uppercase();
            println!("default: {device_name}");
            let locked = LockedDefault {
                flow,
                role,
                device_name,
            };
            assert_eq!(
                enforce_locked_default(&enumerator, &locked).unwrap(),
                LockOutcome::Unchanged
            );
        }
    }

    #[tokio::test]
    async fn lists_apps_with_icons() {
        let audio = audio(Default::default());
        for app in audio.list_apps().await.unwrap() {
            let icon = audio.app_icon(&app.path).await.unwrap();
            println!("{app:?} icon: {:?} bytes", icon.as_ref().map(Vec::len));
            assert!(!app.name.is_empty());
            if let Some(icon) = icon {
                image::load_from_memory(&icon).unwrap();
            }
        }
    }

    #[tokio::test]
    #[ignore = "writes a volume and mute, equal to the current ones"]
    async fn writes_the_level_an_endpoint_already_has() {
        let audio = audio(Default::default());
        let before = first_snapshot(&audio).await;
        let endpoint = before
            .iter()
            .find(|endpoint| {
                let exact = f64::from(endpoint.volume_percent as f32 / 100.0);
                endpoint.is_render && (endpoint.volume_scalar - exact).abs() < 1e-6
            })
            .expect("an endpoint at a whole percentage");
        // By id, then by name because the id is unknown.
        for id in [Some(endpoint.id.clone()), Some("gone".into()), None] {
            let started = Instant::now();
            audio
                .apply_volume(vec![VolumePolicy {
                    endpoint_name_contains: endpoint.name.to_uppercase(),
                    endpoint_id: id.clone(),
                    volume_percent: endpoint.volume_percent,
                    mode: PolicyMode::Set,
                    muted: Some(endpoint.muted),
                }])
                .await
                .unwrap();
            println!("{} by {id:?} in {:?}", endpoint.name, started.elapsed());
        }
        assert_eq!(first_snapshot(&audio).await, before);
    }

    #[test]
    fn volume_notifications_become_events() {
        let (events, mut received) = mpsc::unbounded_channel();
        let endpoint = Endpoint {
            id: "id".into(),
            name: "Speakers".into(),
            is_render: true,
            volume_scalar: 0.0,
            volume_percent: 0,
            muted: false,
        };
        let callback: IAudioEndpointVolumeCallback =
            VolumeNotifications { endpoint, events }.into();
        let mut data = AUDIO_VOLUME_NOTIFICATION_DATA {
            fMasterVolume: 0.58,
            bMuted: true.into(),
            ..Default::default()
        };
        unsafe { callback.OnNotify(&mut data).unwrap() };
        let Ok(AudioEvent::Endpoint(changed)) = received.try_recv() else {
            panic!("no event");
        };
        assert_eq!((changed.volume_percent, changed.muted), (58, true));
        assert_eq!(changed.name, "Speakers");
    }

    #[tokio::test]
    #[ignore = "writes an app's output device, equal to the current one"]
    async fn pins_an_app_to_the_device_it_already_has() {
        let audio = audio(Default::default());
        let before = audio.list_apps().await.unwrap();
        let app = before
            .iter()
            .max_by_key(|app| app.pinned_endpoint_id.is_some())
            .expect("an app with an audio session");
        println!("{} pinned to {:?}", app.name, app.pinned_endpoint_id);
        audio
            .set_app_endpoint(&app.path, app.pinned_endpoint_id.as_deref())
            .await
            .unwrap();
        let after = audio.list_apps().await.unwrap();
        let pin = |apps: &[AppSession]| {
            apps.iter()
                .find(|other| other.path == app.path)
                .and_then(|app| app.pinned_endpoint_id.clone())
        };
        assert_eq!(pin(&before), pin(&after));
    }
}
