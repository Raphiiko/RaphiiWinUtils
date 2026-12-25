//! Types and traits shared between the services. The traits exist where a service's tests need a
//! stand-in for another service or for Windows.

use std::{collections::BTreeSet, path::PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

// ---- Windows audio ----

#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub is_render: bool,
    /// 0.0 to 1.0.
    pub volume_scalar: f64,
    pub volume_percent: u32,
    pub muted: bool,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// Every active endpoint, from the periodic resync or after a device change.
    Snapshot(Vec<Endpoint>),
    /// One endpoint's volume or mute changed.
    Endpoint(Endpoint),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyMode {
    /// Lowers the volume to the target, never raises it.
    Cap,
    Set,
    /// Leaves the volume alone, for a policy that only changes the mute.
    Keep,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VolumePolicy {
    pub endpoint_name_contains: String,
    /// Tried first when known; the name is the fallback.
    pub endpoint_id: Option<String>,
    pub volume_percent: u32,
    pub mode: PolicyMode,
    /// `None` leaves the mute alone.
    pub muted: Option<bool>,
}

/// A wanted volume, mute, or both; `None` leaves that part alone.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LevelChange {
    pub volume_percent: Option<u32>,
    pub muted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppSession {
    pub path: String,
    pub name: String,
    pub started_at: Option<String>,
    /// Endpoint the app is pinned to in Windows; `None` follows the default device.
    pub pinned_endpoint_id: Option<String>,
    pub active_endpoint_ids: Vec<String>,
    pub peak: f32,
}

/// The Windows audio system: `win::audio` implements it, tests fake it.
#[async_trait]
pub trait WindowsAudio: Send + Sync {
    /// Starts watching; sends a first snapshot soon after.
    fn watch(&self, events: mpsc::UnboundedSender<AudioEvent>) -> Result<()>;
    fn stop(&self);
    /// Fails, naming the policies, when an endpoint does not exist.
    async fn apply_volume(&self, policies: Vec<VolumePolicy>) -> Result<()>;
    async fn list_apps(&self) -> Result<Vec<AppSession>>;
    /// Pins an app to a render endpoint; `None` returns it to the Windows default.
    async fn set_app_endpoint(&self, path: &str, endpoint_id: Option<&str>) -> Result<()>;
    /// The app's icon as PNG bytes; `None` when the executable has none.
    async fn app_icon(&self, path: &str) -> Result<Option<Vec<u8>>>;
}

// ---- Audio services ----

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelState {
    pub channel_name: String,
    pub preset_patch: u32,
    pub endpoint: Endpoint,
    pub gain_db: f64,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppChannelRoute {
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    pub playing: bool,
    /// `None` when the app is pinned to a device outside the channels.
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_device: Option<String>,
    /// Channels or devices where the app has an open session.
    pub plays_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeSummary {
    pub id: String,
    pub name: String,
    pub output_device_name: String,
    pub mic: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicSummary {
    pub id: String,
    pub name: String,
    pub input_slot: String,
}

/// Errors the caller caused; the control API answers them with a 4xx. Found with
/// `error.downcast_ref::<RequestError>()`.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("Unknown audio mode: {0}")]
    UnknownMode(String),
    #[error("Unknown audio mic: {0}")]
    UnknownMic(String),
    #[error("Unknown audio channel: {0}")]
    UnknownChannel(String),
    #[error("Audio volume must be an integer from 0 to 100, received: {0}")]
    InvalidVolume(String),
    #[error("{0}")]
    Wallpaper(String),
}

/// `audio::modes::AudioModeService`.
#[async_trait]
pub trait AudioModes: Send + Sync {
    fn list_modes(&self) -> Vec<ModeSummary>;
    fn list_mics(&self) -> Vec<MicSummary>;
    async fn apply_mode(&self, id: &str) -> Result<ModeSummary>;
    async fn apply_mic(&self, id: &str) -> Result<MicSummary>;
}

/// What the audio mode service tells about a switch that succeeded. `mqtt::MqttSync` listens.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioModeEvent {
    /// The mode, which also switched to its mic.
    Mode(ModeSummary),
    Mic(String),
}

/// `audio::channels::ChannelVolumeService`.
#[async_trait]
pub trait ChannelVolumes: Send + Sync {
    /// Sorted by preset patch; only channels whose endpoint exists.
    fn list_states(&self) -> Vec<ChannelState>;
    fn subscribe(&self) -> broadcast::Receiver<ChannelState>;
    fn channel_names(&self) -> Vec<String>;
    /// The channel on the Windows default playback device, where unpinned apps play.
    fn default_channel(&self) -> Option<String>;
    async fn set_level(&self, channel: &str, change: LevelChange) -> Result<()>;
    async fn list_apps(&self) -> Result<Vec<AppChannelRoute>>;
    async fn set_app_channel(&self, path: &str, channel: &str) -> Result<()>;
    async fn app_icon(&self, path: &str) -> Result<Option<Vec<u8>>>;
}

/// `mqtt-audio-state.json`: the last confirmed mode, mic and volumes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SavedAudioState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<String>,
    pub channel_volumes: indexmap::IndexMap<String, u32>,
}

impl SavedAudioState {
    pub fn load(data_dir: &std::path::Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &std::path::Path) -> Result<()> {
        write_atomic(
            &Self::path(data_dir),
            format!("{}\n", serde_json::to_string(self)?),
        )
    }

    fn path(data_dir: &std::path::Path) -> PathBuf {
        data_dir.join("mqtt-audio-state.json")
    }
}

/// Replaces `path` in one step, so a crash cannot leave a half-written file.
pub fn write_atomic(path: &std::path::Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    std::fs::write(&temp, bytes)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

// ---- VR recovery ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VrAction {
    Start,
    SoftRecover,
    HardRecover,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VrPhase {
    #[default]
    Idle,
    Starting,
    SoftRecovering,
    Preparing,
    StoppingVrStack,
    RebootCommanded,
    AwaitingRwuAfterBoot,
    WaitingForDesktop,
    WaitingForMatrix,
    SettingAudioMode,
    TurningLighthousesOff,
    TurningLighthousesOn,
    TurningDeskMonitorsOff,
    WaitingForSteam,
    #[serde(rename = "waiting-for-steamvr")]
    WaitingForSteamVr,
    WaitingForOyasumi,
    #[serde(rename = "launching-vrchat")]
    LaunchingVrChat,
    VerifyingRejoin,
    Completed,
    CompletedWithWarning,
    FailedNeedsAttention,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VrStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<VrAction>,
    pub phase: VrPhase,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_marker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_phases: Option<Vec<VrPhase>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_phases: Option<Vec<VrPhase>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepared: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VrRequestResult {
    pub accepted: bool,
    pub operation_id: Option<String>,
    pub reason: Option<String>,
}

/// Runs right before the reboot, so MQTT can flush the final status.
pub type BeforeReboot =
    Box<dyn FnOnce() -> futures_util::future::BoxFuture<'static, Result<()>> + Send>;

/// `vr_recovery::VrRecoveryService`.
#[async_trait]
pub trait VrRecovery: Send + Sync {
    fn status(&self) -> VrStatus;
    fn subscribe(&self) -> broadcast::Receiver<VrStatus>;
    async fn prepare(&self, action: VrAction, operation_id: &str) -> VrRequestResult;
    /// `phase` is one of the four phases Home Assistant runs itself.
    async fn report_external_phase(
        &self,
        operation_id: &str,
        phase: VrPhase,
        completed: bool,
    ) -> VrRequestResult;
    async fn start_vrchat(&self, operation_id: Option<String>) -> VrRequestResult;
    async fn recover_last_instance(&self, operation_id: Option<String>) -> VrRequestResult;
    async fn hard_recover(&self, operation_id: String, before: BeforeReboot) -> VrRequestResult;
    async fn resume_hard_recovery(&self, operation_id: &str) -> VrRequestResult;
    async fn cancel(&self, operation_id: Option<&str>, reason: Option<&str>) -> VrRequestResult;
}

// ---- Processes ----

/// `win::processes::Processes`. Names are without `.exe` and compare case-insensitively.
#[async_trait]
pub trait ProcessControl: Send + Sync {
    /// The given names that run now, lowercased.
    fn running(&self, names: &[&str]) -> Result<BTreeSet<String>>;
    /// Process ids of executables under `dir`.
    fn ids_under(&self, dir: &std::path::Path) -> Result<Vec<u32>>;
    fn kill(&self, id: u32) -> Result<()>;
    /// Force-stops every process running under one of the names now, with its children, and
    /// waits for the exit.
    async fn stop(&self, names: &[&str]) -> Result<()>;
}

// ---- Clipboard and foreground window ----

/// Which application holds the foreground. `process` is lowercased, without `.exe`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Foreground {
    pub process: Option<String>,
    pub title: Option<String>,
    pub pid: u32,
}

/// Desktop notifications. `win::toast::Toaster` implements it.
pub trait Notifier: Send + Sync {
    fn send(&self, title: &str, body: &str);
}

// ---- What the control server asks of the other services ----

#[async_trait]
pub trait DictationControl: Send + Sync {
    /// `{available, enabled, connected, muted}`.
    fn status(&self) -> serde_json::Value;
    async fn set_enabled(&self, enabled: bool) -> Result<()>;
}

#[async_trait]
pub trait QwenPermission: Send + Sync {
    /// `{allowed, reason}`.
    async fn load_permission(&self) -> serde_json::Value;
}

pub trait UpdateChecks: Send + Sync {
    fn status(&self) -> serde_json::Value;
    /// False when the updater is inactive or a check already runs.
    fn request_check(&self, reason: &str) -> bool;
}
