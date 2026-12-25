//! Follows the Windows volume of the channel endpoints, mirrors it to Matrix preset patches, and
//! routes apps to channels.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::json;
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout},
};

use crate::{
    config::{AppConfig, AudioChannelConfig, AudioConfig},
    logger::Logger,
    matrix::{MatrixLink, VbanClient},
    types::{
        AppChannelRoute, AudioEvent, ChannelState, ChannelVolumes, Endpoint, LevelChange,
        PolicyMode, RequestError, VolumePolicy, WindowsAudio,
    },
};

const RECENT_EVENT_PROTECTION: Duration = Duration::from_millis(2_500);
const VOLUME_EPSILON: f64 = 0.00001;
const MATRIX_SYNC_GAP: Duration = Duration::from_millis(10);
const WINDOWS_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ChannelVolumeService {
    config: AppConfig,
    windows: Arc<dyn WindowsAudio>,
    matrix: Arc<dyn MatrixLink>,
    writer: Arc<VolumeWriter>,
    log: Logger,
    /// The last known state per preset patch. A channel whose endpoint disappears keeps it, because
    /// the endpoints vanish for a moment whenever Matrix restarts.
    states: Mutex<BTreeMap<u32, ChannelState>>,
    names_by_id: Mutex<HashMap<String, String>>,
    render_names: watch::Sender<Vec<String>>,
    changes: broadcast::Sender<ChannelState>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ChannelVolumeService {
    pub fn new(config: &AppConfig, windows: Arc<dyn WindowsAudio>, log: &Logger) -> Arc<Self> {
        let matrix = Arc::new(VbanClient::new(&config.matrix));
        Self::with_matrix(config, windows, matrix, log)
    }

    pub(crate) fn with_matrix(
        config: &AppConfig,
        windows: Arc<dyn WindowsAudio>,
        matrix: Arc<dyn MatrixLink>,
        log: &Logger,
    ) -> Arc<Self> {
        Arc::new(Self {
            config: config.clone(),
            writer: Arc::new(VolumeWriter {
                windows: windows.clone(),
                writes: Mutex::default(),
            }),
            windows,
            matrix,
            log: log.child("channel-volume"),
            states: Mutex::default(),
            names_by_id: Mutex::default(),
            render_names: watch::Sender::default(),
            changes: broadcast::Sender::new(256),
            task: Mutex::default(),
        })
    }

    pub fn start(self: &Arc<Self>) -> Result<()> {
        let (sender, events) = mpsc::unbounded_channel();
        self.windows.watch(sender)?;
        let task = tokio::spawn(self.clone().run(events));
        *self.task.lock().unwrap() = Some(task);
        Ok(())
    }

    pub fn stop(&self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        self.windows.stop();
        self.states.lock().unwrap().clear();
    }

    /// Sorted names of the active Windows render endpoints; notifies when they change.
    pub fn render_endpoint_names(&self) -> watch::Receiver<Vec<String>> {
        self.render_names.subscribe()
    }

    /// Drops the policies that the last known volumes prove to be no-ops. Unknown endpoints stay.
    pub(crate) fn policies_that_need_apply(
        &self,
        policies: Vec<VolumePolicy>,
    ) -> Vec<VolumePolicy> {
        let states = self.states.lock().unwrap();
        let needs_apply = |policy: &VolumePolicy| {
            states
                .values()
                .find(|state| contains(&state.endpoint.name, &policy.endpoint_name_contains))
                .is_none_or(|state| match policy.mode {
                    PolicyMode::Cap => state.endpoint.volume_percent > policy.volume_percent,
                    PolicyMode::Set => state.endpoint.volume_percent != policy.volume_percent,
                    PolicyMode::Keep => true,
                })
        };
        policies.into_iter().filter(needs_apply).collect()
    }

    async fn run(self: Arc<Self>, mut events: mpsc::UnboundedReceiver<AudioEvent>) {
        let mut endpoints = Endpoints::default();
        let mut seen = HashSet::new();
        let mut synced = HashMap::new();
        let mut pending = BTreeMap::new();
        let mut sync_at = Instant::now();
        let resync_ms = self.config.matrix.resync_every_ms;
        let period = Duration::from_millis(resync_ms.max(1));
        let mut resync = interval_at(Instant::now() + period, period);
        resync.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else {
                        self.log.error("Windows audio events ended", json!(null));
                        return;
                    };
                    if !endpoints.merge(event, Instant::now()) {
                        continue;
                    }
                    self.publish_endpoints(&endpoints, &mut seen);
                    for state in channel_states(endpoints.latest.values(), &self.config.audio) {
                        let value = (state.gain_db, state.muted);
                        if synced.insert(state.preset_patch, value) != Some(value) {
                            pending.insert(state.preset_patch, state.clone());
                        }
                        let previous =
                            self.states.lock().unwrap().insert(state.preset_patch, state.clone());
                        if previous.as_ref() != Some(&state) {
                            let _ = self.changes.send(state);
                        }
                    }
                }
                _ = resync.tick(), if resync_ms > 0 => {
                    pending.extend(self.states.lock().unwrap().clone());
                }
                () = sleep_until(sync_at), if !pending.is_empty() => {
                    for state in std::mem::take(&mut pending).into_values() {
                        self.sync_to_matrix(&state).await;
                    }
                    sync_at = Instant::now() + MATRIX_SYNC_GAP;
                }
            }
        }
    }

    fn publish_endpoints(&self, endpoints: &Endpoints, seen: &mut HashSet<String>) {
        let all = endpoints.latest.values();
        *self.names_by_id.lock().unwrap() = all
            .clone()
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        let mut names: Vec<_> = all
            .clone()
            .filter(|endpoint| endpoint.is_render)
            .map(|endpoint| endpoint.name.clone())
            .collect();
        names.sort();
        self.render_names.send_if_modified(|current| {
            let changed = *current != names;
            *current = names;
            changed
        });
        for endpoint in all {
            if seen.insert(endpoint.id.clone()) {
                self.log.info(
                    "Audio endpoint detected",
                    json!({
                        "name": endpoint.name,
                        "dataFlow": if endpoint.is_render { "Render" } else { "Capture" },
                        "volumePercent": endpoint.volume_percent,
                        "muted": endpoint.muted
                    }),
                );
            }
        }
    }

    async fn sync_to_matrix(&self, state: &ChannelState) {
        let command = format!(
            "PresetPatch[{patch}].Gain = {:.1};\nPresetPatch[{patch}].Mute = {};",
            state.gain_db,
            u8::from(state.muted),
            patch = state.preset_patch
        );
        if let Err(error) = self.matrix.send(&command).await {
            self.log.error(
                "Failed to sync channel to Matrix",
                json!({"channel": state.channel_name, "error": format!("{error:#}")}),
            );
        }
    }

    fn channel(&self, name: &str) -> Result<&AudioChannelConfig> {
        self.config
            .audio
            .channels
            .iter()
            .find(|channel| channel.name.to_lowercase() == name.to_lowercase())
            .ok_or_else(|| RequestError::UnknownChannel(name.into()).into())
    }

    fn endpoint_id(&self, channel: &AudioChannelConfig) -> Option<String> {
        let states = self.states.lock().unwrap();
        Some(states.get(&channel.preset_patch)?.endpoint.id.clone())
    }
}

#[async_trait]
impl ChannelVolumes for ChannelVolumeService {
    fn list_states(&self) -> Vec<ChannelState> {
        self.states.lock().unwrap().values().cloned().collect()
    }

    fn subscribe(&self) -> broadcast::Receiver<ChannelState> {
        self.changes.subscribe()
    }

    fn channel_names(&self) -> Vec<String> {
        let channels = &self.config.audio.channels;
        channels
            .iter()
            .map(|channel| channel.name.clone())
            .collect()
    }

    fn default_channel(&self) -> Option<String> {
        let playback = &self.config.audio.locked_default_devices.playback;
        let mut channels = self.config.audio.channels.iter();
        channels
            .find(|channel| contains(playback, &channel.endpoint_name_contains))
            .map(|channel| channel.name.clone())
    }

    async fn set_level(&self, channel: &str, change: LevelChange) -> Result<()> {
        let channel = self.channel(channel)?;
        let (mode, volume_percent) = match change.volume_percent {
            Some(percent) if percent > 100 => {
                return Err(RequestError::InvalidVolume(percent.to_string()).into());
            }
            Some(percent) => (PolicyMode::Set, percent),
            None => (PolicyMode::Keep, 0),
        };
        self.writer
            .write(VolumePolicy {
                endpoint_name_contains: channel.endpoint_name_contains.clone(),
                endpoint_id: self.endpoint_id(channel),
                volume_percent,
                mode,
                muted: change.muted,
            })
            .await
    }

    async fn list_apps(&self) -> Result<Vec<AppChannelRoute>> {
        let sessions = limited(self.windows.list_apps()).await?;
        let channels: HashMap<_, _> = self
            .list_states()
            .into_iter()
            .map(|state| (state.endpoint.id, state.channel_name))
            .collect();
        let names = self.names_by_id.lock().unwrap();
        let describe = |id: &String| {
            let name = channels.get(id).or_else(|| names.get(id));
            name.map_or("an unknown device", String::as_str).to_owned()
        };
        let default_channel = self.default_channel();

        Ok(sessions
            .into_iter()
            .map(|session| {
                let pinned = session.pinned_endpoint_id.as_ref();
                let mut plays_on = Vec::new();
                for name in session.active_endpoint_ids.iter().map(&describe) {
                    if !plays_on.contains(&name) {
                        plays_on.push(name);
                    }
                }
                AppChannelRoute {
                    path: session.path,
                    name: session.name,
                    started_at: session.started_at,
                    playing: session.peak > 0.001,
                    channel: match pinned {
                        Some(id) => channels.get(id).cloned(),
                        None => default_channel.clone(),
                    },
                    pinned_device: pinned
                        .filter(|id| !channels.contains_key(*id))
                        .map(describe),
                    plays_on,
                }
            })
            .collect())
    }

    async fn set_app_channel(&self, path: &str, channel: &str) -> Result<()> {
        let channel = self.channel(channel)?;
        // Unpinned apps follow the default device, so they also follow a later change of it.
        if self.default_channel().as_ref() == Some(&channel.name) {
            return limited(self.windows.set_app_endpoint(path, None)).await;
        }
        let id = self
            .endpoint_id(channel)
            .with_context(|| format!("Audio channel {} has no active endpoint", channel.name))?;
        limited(self.windows.set_app_endpoint(path, Some(&id))).await
    }

    async fn app_icon(&self, path: &str) -> Result<Option<Vec<u8>>> {
        limited(self.windows.app_icon(path)).await
    }
}

/// Applies policies now, without coalescing.
pub(crate) async fn apply_volume(
    windows: &dyn WindowsAudio,
    policies: Vec<VolumePolicy>,
) -> Result<()> {
    if policies.is_empty() {
        return Ok(());
    }
    limited(windows.apply_volume(policies)).await
}

async fn limited<T>(call: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(WINDOWS_TIMEOUT, call)
        .await
        .context("Windows audio command timed out")?
}

fn contains(name: &str, part: &str) -> bool {
    name.to_lowercase().contains(&part.to_lowercase())
}

/// Writes one endpoint's level at a time. A slider sends values faster than Windows takes them,
/// so while a write runs only the newest volume and mute wait, and their result answers every
/// waiting caller.
struct VolumeWriter {
    windows: Arc<dyn WindowsAudio>,
    /// By endpoint name; an entry exists while a task writes that endpoint.
    writes: Mutex<HashMap<String, QueuedWrite>>,
}

#[derive(Default)]
struct QueuedWrite {
    policy: Option<VolumePolicy>,
    waiters: Vec<oneshot::Sender<Result<(), String>>>,
}

impl VolumeWriter {
    async fn write(self: &Arc<Self>, policy: VolumePolicy) -> Result<()> {
        let (done, result) = oneshot::channel();
        let endpoint = policy.endpoint_name_contains.clone();
        let idle = {
            let mut writes = self.writes.lock().unwrap();
            let idle = !writes.contains_key(&endpoint);
            let write = writes.entry(endpoint.clone()).or_default();
            write.policy = Some(match write.policy.take() {
                Some(waiting) => supersede(waiting, policy),
                None => policy,
            });
            write.waiters.push(done);
            idle
        };
        if idle {
            tokio::spawn(self.clone().drain(endpoint));
        }
        result.await?.map_err(|error| anyhow!(error))
    }

    async fn drain(self: Arc<Self>, endpoint: String) {
        loop {
            let (policy, waiters) = {
                let mut writes = self.writes.lock().unwrap();
                let next = writes.get_mut(&endpoint).and_then(|write| {
                    Some((write.policy.take()?, std::mem::take(&mut write.waiters)))
                });
                let Some(next) = next else {
                    writes.remove(&endpoint);
                    return;
                };
                next
            };
            let result = apply_volume(&*self.windows, vec![policy])
                .await
                .map_err(|error| format!("{error:#}"));
            for waiter in waiters {
                let _ = waiter.send(result.clone());
            }
        }
    }
}

/// `newer`, with the part of `waiting` that it leaves alone.
fn supersede(waiting: VolumePolicy, newer: VolumePolicy) -> VolumePolicy {
    let muted = newer.muted.or(waiting.muted);
    let volume = if newer.mode == PolicyMode::Keep {
        waiting
    } else {
        newer
    };
    VolumePolicy { muted, ..volume }
}

/// The active endpoints, merged from snapshots and single events.
#[derive(Default)]
struct Endpoints {
    latest: IndexMap<String, Endpoint>,
    last_event_at: HashMap<String, Instant>,
}

impl Endpoints {
    /// Whether anything changed. A snapshot may be older than an event that came just before it,
    /// so it does not overwrite an endpoint with a recent event.
    fn merge(&mut self, event: AudioEvent, now: Instant) -> bool {
        match event {
            AudioEvent::Endpoint(endpoint) => {
                self.last_event_at.insert(endpoint.id.clone(), now);
                self.upsert(endpoint)
            }
            AudioEvent::Snapshot(endpoints) => {
                let ids: HashSet<_> = endpoints.iter().map(|e| e.id.clone()).collect();
                let mut changed = false;
                for endpoint in endpoints {
                    let event_at = self.last_event_at.get(&endpoint.id);
                    let recent = event_at.is_some_and(|at| now - *at < RECENT_EVENT_PROTECTION);
                    if !(recent && self.latest.contains_key(&endpoint.id)) {
                        changed |= self.upsert(endpoint);
                    }
                }
                let count = self.latest.len();
                self.latest.retain(|id, _| ids.contains(id));
                self.last_event_at.retain(|id, _| ids.contains(id));
                changed || self.latest.len() != count
            }
        }
    }

    fn upsert(&mut self, endpoint: Endpoint) -> bool {
        let same = self.latest.get(&endpoint.id).is_some_and(|previous| {
            previous.name == endpoint.name
                && previous.is_render == endpoint.is_render
                && (previous.volume_scalar - endpoint.volume_scalar).abs() < VOLUME_EPSILON
                && previous.muted == endpoint.muted
        });
        if !same {
            self.latest.insert(endpoint.id.clone(), endpoint);
        }
        !same
    }
}

fn channel_states<'a>(
    endpoints: impl Iterator<Item = &'a Endpoint> + Clone,
    config: &AudioConfig,
) -> Vec<ChannelState> {
    let state = |channel: &AudioChannelConfig| {
        let endpoint = endpoints.clone().find(|endpoint| {
            endpoint.is_render && contains(&endpoint.name, &channel.endpoint_name_contains)
        })?;
        let gain_db = scalar_to_db(endpoint.volume_scalar, config.min_db, config.max_db);
        Some(ChannelState {
            channel_name: channel.name.clone(),
            preset_patch: channel.preset_patch,
            endpoint: endpoint.clone(),
            // Adding zero turns -0.0 into 0.0, which would print as "-0.0".
            gain_db: (gain_db * 10.0).round() / 10.0 + 0.0,
            muted: endpoint.muted || (config.zero_volume_mutes && endpoint.volume_scalar <= 0.0001),
        })
    };
    config.channels.iter().filter_map(state).collect()
}

/// A squared amplitude taper gives a conventional perceptual volume control:
/// gain = scalar², therefore dB = 20 log10(gain) = 40 log10(scalar).
fn scalar_to_db(scalar: f64, min_db: f64, max_db: f64) -> f64 {
    let scalar = scalar.clamp(0.0, 1.0);
    if scalar == 0.0 {
        return min_db;
    }
    (max_db + 40.0 * scalar.log10()).clamp(min_db, max_db)
}

#[cfg(test)]
pub(crate) mod tests {
    use tokio::{sync::Semaphore, time::sleep};

    use super::*;
    use crate::types::AppSession;

    /// Records what the services ask of Windows.
    pub(crate) struct FakeWindows {
        pub batches: Mutex<Vec<Vec<VolumePolicy>>>,
        pub pins: Mutex<Vec<(String, Option<String>)>>,
        pub sessions: Vec<AppSession>,
        /// Volume writes that may finish.
        pub permits: Semaphore,
        pub events: Mutex<Option<mpsc::UnboundedSender<AudioEvent>>>,
        /// Shared with the fake Matrix, to check the order across both.
        pub trace: Arc<Mutex<Vec<String>>>,
    }

    impl Default for FakeWindows {
        fn default() -> Self {
            Self {
                batches: Mutex::default(),
                pins: Mutex::default(),
                sessions: Vec::new(),
                permits: Semaphore::new(1_000),
                events: Mutex::default(),
                trace: Arc::default(),
            }
        }
    }

    impl FakeWindows {
        pub(crate) fn emit(&self, event: AudioEvent) {
            let events = self.events.lock().unwrap();
            events.as_ref().unwrap().send(event).unwrap();
        }

        fn volumes(&self) -> Vec<u32> {
            let batches = self.batches.lock().unwrap();
            batches.iter().flatten().map(|p| p.volume_percent).collect()
        }
    }

    #[async_trait]
    impl WindowsAudio for FakeWindows {
        fn watch(&self, events: mpsc::UnboundedSender<AudioEvent>) -> Result<()> {
            *self.events.lock().unwrap() = Some(events);
            Ok(())
        }

        fn stop(&self) {}

        async fn apply_volume(&self, policies: Vec<VolumePolicy>) -> Result<()> {
            let mode = format!("{:?}", policies[0].mode);
            self.trace.lock().unwrap().push(mode);
            self.batches.lock().unwrap().push(policies);
            self.permits.acquire().await?.forget();
            Ok(())
        }

        async fn list_apps(&self) -> Result<Vec<AppSession>> {
            Ok(self.sessions.clone())
        }

        async fn set_app_endpoint(&self, path: &str, id: Option<&str>) -> Result<()> {
            let pin = (path.into(), id.map(Into::into));
            self.pins.lock().unwrap().push(pin);
            Ok(())
        }

        async fn app_icon(&self, _path: &str) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[derive(Default)]
    struct SentCommands(Mutex<Vec<String>>);

    impl SentCommands {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[async_trait]
    impl MatrixLink for SentCommands {
        async fn send(&self, command: &str) -> Result<()> {
            self.0.lock().unwrap().push(command.into());
            Ok(())
        }

        async fn request(&self, _: &str, _: Duration) -> Result<String> {
            unreachable!()
        }
    }

    pub(crate) fn endpoint(name: &str, scalar: f64) -> Endpoint {
        Endpoint {
            id: format!("{}-id", name.split(' ').next().unwrap().to_lowercase()),
            name: name.into(),
            is_render: true,
            volume_scalar: scalar,
            volume_percent: (scalar * 100.0).round() as u32,
            muted: false,
        }
    }

    fn all_endpoints() -> Vec<Endpoint> {
        ["System", "Browser", "Voice", "Music", "Game"]
            .iter()
            .map(|name| endpoint(&format!("{name} Audio (VB-Audio Matrix VAIO)"), 0.5))
            .chain([endpoint("Headset", 0.5)])
            .collect()
    }

    async fn started(
        windows: FakeWindows,
    ) -> (
        Arc<ChannelVolumeService>,
        Arc<FakeWindows>,
        Arc<SentCommands>,
    ) {
        let (windows, matrix) = (Arc::new(windows), Arc::new(SentCommands::default()));
        let service = ChannelVolumeService::with_matrix(
            &AppConfig::default(),
            windows.clone(),
            matrix.clone(),
            &Logger::stderr(),
        );
        service.start().unwrap();
        windows.emit(AudioEvent::Snapshot(all_endpoints()));
        sleep(Duration::from_millis(50)).await;
        (service, windows, matrix)
    }

    fn volume(percent: u32) -> LevelChange {
        LevelChange {
            volume_percent: Some(percent),
            muted: None,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 0.000001, "{actual} {expected}");
    }

    #[test]
    fn maps_the_windows_scalar_with_a_squared_amplitude_taper() {
        assert_eq!(scalar_to_db(0.0, -60.0, 0.0), -60.0);
        assert_close(scalar_to_db(0.2, -60.0, 0.0), -27.95880017344075);
        assert_close(scalar_to_db(0.4, -60.0, 0.0), -15.917600346881503);
        assert_close(scalar_to_db(0.6, -60.0, 0.0), -8.873949984654253);
        assert_close(scalar_to_db(0.8, -60.0, 0.0), -3.876400520322257);
        assert_eq!(scalar_to_db(1.0, -60.0, 0.0), 0.0);
        assert_eq!(scalar_to_db(-1.0, -60.0, 0.0), -60.0);
        assert_eq!(scalar_to_db(2.0, -60.0, 0.0), 0.0);
        assert_close(scalar_to_db(0.25, -40.0, 8.0), -16.082399653118497);
        assert_close(scalar_to_db(0.75, -40.0, 8.0), 3.002450321273423);
    }

    #[test]
    fn mutes_at_zero_volume_and_never_yields_negative_zero() {
        let config = AppConfig::default().audio;
        let state = |scalar| {
            let endpoint = endpoint("System Audio", scalar);
            channel_states([&endpoint].into_iter(), &config).remove(0)
        };
        assert_eq!((state(0.0).gain_db, state(0.0).muted), (-60.0, true));
        assert_eq!(format!("{:.1}", state(0.999).gain_db), "0.0");
        assert!(!state(0.999).muted);
    }

    #[tokio::test(start_paused = true)]
    async fn maps_app_pins_to_channels_and_unpinned_apps_to_the_default_channel() {
        let session = |path: &str, pinned: Option<&str>, active: &[&str]| AppSession {
            path: path.into(),
            name: path.into(),
            started_at: None,
            pinned_endpoint_id: pinned.map(Into::into),
            active_endpoint_ids: active.iter().map(|id| id.to_string()).collect(),
            peak: 0.0,
        };
        let (service, ..) = started(FakeWindows {
            sessions: vec![
                session("game.exe", Some("game-id"), &[]),
                session("new.exe", None, &["system-id"]),
                session("discord.exe", None, &["voice-id", "voice-id", "gone-id"]),
                session("fixed.exe", Some("headset-id"), &[]),
            ],
            ..Default::default()
        })
        .await;

        let apps = service.list_apps().await.unwrap();
        assert_eq!(service.default_channel().as_deref(), Some("System"));
        assert_eq!(apps[0].channel.as_deref(), Some("Game"));
        assert_eq!(apps[0].pinned_device, None);
        assert_eq!(apps[1].channel.as_deref(), Some("System"));
        assert_eq!(apps[2].plays_on, ["Voice", "an unknown device"]);
        assert_eq!(apps[3].channel, None);
        assert_eq!(apps[3].pinned_device.as_deref(), Some("Headset"));
    }

    #[tokio::test(start_paused = true)]
    async fn moving_an_app_to_the_default_channel_clears_its_pin() {
        let (service, windows, _) = started(FakeWindows::default()).await;
        service.set_app_channel("game.exe", "game").await.unwrap();
        service.set_app_channel("game.exe", "System").await.unwrap();
        assert_eq!(
            *windows.pins.lock().unwrap(),
            [
                ("game.exe".to_owned(), Some("game-id".to_owned())),
                ("game.exe".to_owned(), None)
            ]
        );
        let error = service.set_app_channel("game.exe", "x").await.unwrap_err();
        assert!(error.is::<RequestError>());
    }

    #[tokio::test(start_paused = true)]
    async fn coalesces_queued_volume_writes_to_the_latest_value() {
        let (service, windows, _) = started(FakeWindows {
            permits: Semaphore::new(0),
            ..Default::default()
        })
        .await;
        let set = |percent| {
            let service = service.clone();
            tokio::spawn(async move { service.set_level("Game", volume(percent)).await })
        };
        let settle = || sleep(Duration::from_millis(1));

        let first = set(10);
        settle().await;
        let second = set(20);
        settle().await;
        let third = set(30);
        settle().await;
        assert_eq!(windows.volumes(), [10]);
        windows.permits.add_permits(1);
        settle().await;
        assert_eq!(windows.volumes(), [10, 30]);
        assert!(first.is_finished() && !second.is_finished());
        windows.permits.add_permits(1);
        for write in [first, second, third] {
            write.await.unwrap().unwrap();
        }
        let id = windows.batches.lock().unwrap()[1][0].endpoint_id.clone();
        assert_eq!(id.as_deref(), Some("game-id"));
        assert!(service.writer.writes.lock().unwrap().is_empty());

        let error = service.set_level("Game", volume(101)).await.unwrap_err();
        assert!(error.is::<RequestError>());
        // A write Windows never finishes fails, and the next one starts afresh.
        assert!(service.set_level("Game", volume(40)).await.is_err());
        windows.permits.add_permits(1);
        service.set_level("Game", volume(50)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_volume_and_mute_are_written_together() {
        let (service, windows, _) = started(FakeWindows {
            permits: Semaphore::new(0),
            ..Default::default()
        })
        .await;
        let mute = |muted| LevelChange {
            muted: Some(muted),
            ..Default::default()
        };
        for change in [mute(false), volume(20), mute(true), volume(30)] {
            let service = service.clone();
            tokio::spawn(async move { service.set_level("Game", change).await });
            sleep(Duration::from_millis(1)).await;
        }
        windows.permits.add_permits(2);
        sleep(Duration::from_millis(1)).await;
        let batches = windows.batches.lock().unwrap();
        let written: Vec<_> = batches
            .iter()
            .flatten()
            .map(|policy| (policy.mode, policy.volume_percent, policy.muted))
            .collect();
        assert_eq!(
            written,
            [
                (PolicyMode::Keep, 0, Some(false)),
                (PolicyMode::Set, 30, Some(true))
            ]
        );
    }

    #[test]
    fn a_snapshot_does_not_overwrite_a_recent_event() {
        let mut endpoints = Endpoints::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let snapshot = |scalar| AudioEvent::Snapshot(vec![endpoint("System Audio", scalar)]);
        assert!(endpoints.merge(snapshot(0.5), start));
        assert!(!endpoints.merge(snapshot(0.5), start));
        let event = AudioEvent::Endpoint(endpoint("System Audio", 0.7));
        assert!(endpoints.merge(event, start));
        assert!(!endpoints.merge(snapshot(0.5), at(2_499)));
        assert_eq!(endpoints.latest["system-id"].volume_scalar, 0.7);
        assert!(endpoints.merge(snapshot(0.5), at(2_500)));
        assert_eq!(endpoints.latest["system-id"].volume_scalar, 0.5);
        assert!(endpoints.merge(AudioEvent::Snapshot(vec![]), at(2_501)));
        assert!(endpoints.latest.is_empty() && endpoints.last_event_at.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn mirrors_changes_to_matrix_and_resends_all_channels_on_resync() {
        let (service, windows, matrix) = started(FakeWindows::default()).await;
        let states = service.list_states();
        assert_eq!(states.len(), 5);
        assert_eq!(states[0].channel_name, "System");
        assert_eq!(service.render_endpoint_names().borrow().len(), 6);
        let sent = matrix.take();
        assert_eq!(sent.len(), 5);
        assert_eq!(
            sent[0],
            "PresetPatch[1].Gain = -12.0;\nPresetPatch[1].Mute = 0;"
        );

        let mut changes = service.subscribe();
        for scalar in [0.6, 0.7, 0.8] {
            windows.emit(AudioEvent::Endpoint(endpoint(
                "Game Audio (VB-Audio Matrix VAIO)",
                scalar,
            )));
            sleep(Duration::from_millis(1)).await;
        }
        sleep(Duration::from_millis(50)).await;
        // The first value goes out at once, the last one after the gap.
        assert_eq!(
            matrix.take(),
            [
                "PresetPatch[5].Gain = -8.9;\nPresetPatch[5].Mute = 0;",
                "PresetPatch[5].Gain = -3.9;\nPresetPatch[5].Mute = 0;"
            ]
        );
        for percent in [60, 70, 80] {
            assert_eq!(changes.try_recv().unwrap().endpoint.volume_percent, percent);
        }
        assert!(changes.try_recv().is_err());

        sleep(Duration::from_secs(5)).await;
        assert_eq!(matrix.take().len(), 5);
        service.stop();
        assert!(service.list_states().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn drops_only_the_policies_that_would_change_nothing() {
        let (service, ..) = started(FakeWindows::default()).await;
        let policy = |name: &str, volume_percent, mode| VolumePolicy {
            endpoint_name_contains: name.into(),
            endpoint_id: None,
            volume_percent,
            mode,
            muted: None,
        };
        let needed = service.policies_that_need_apply(vec![
            policy("system audio", 50, PolicyMode::Cap),
            policy("system audio", 49, PolicyMode::Cap),
            policy("Game Audio", 50, PolicyMode::Set),
            policy("Game Audio", 51, PolicyMode::Set),
            policy("Unknown", 50, PolicyMode::Cap),
        ]);
        let left: Vec<_> = needed.iter().map(|p| p.volume_percent).collect();
        assert_eq!(left, [49, 51, 50]);
    }
}
