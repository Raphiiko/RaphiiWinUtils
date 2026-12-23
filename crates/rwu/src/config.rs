use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DEFAULTS: &str = include_str!("../assets/default-config.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub matrix: MatrixConfig,
    pub audio: AudioConfig,
    pub audio_modes: AudioModesConfig,
    pub mqtt: MqttConfig,
    pub clipboard: ClipboardConfig,
    pub dictation_mute: DictationMuteConfig,
    pub doorbell: DoorbellConfig,
    pub vr_chat_recovery: VrChatRecoveryConfig,
    pub vr_stack_startup: VrStackStartupConfig,
    pub hard_recovery: HardRecoveryConfig,
    pub updater: UpdaterConfig,
    pub control: ControlConfig,
    pub panel_context: PanelContextConfig,
    pub notifications: NotificationConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatrixConfig {
    pub host: String,
    pub port: u16,
    pub stream_name: String,
    pub resync_every_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConfig {
    pub endpoint_resync_ms: u64,
    pub min_db: f64,
    pub max_db: f64,
    pub zero_volume_mutes: bool,
    pub channels: Vec<AudioChannelConfig>,
    pub locked_default_devices: LockedDefaultDevicesConfig,
}

/// Windows default devices that are set back whenever something changes them. Empty skips a role.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockedDefaultDevicesConfig {
    pub playback: String,
    pub communications_playback: String,
    pub recording: String,
    pub communications_recording: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioChannelConfig {
    pub name: String,
    pub endpoint_name_contains: String,
    pub preset_patch: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioModesConfig {
    pub main_output_slot: String,
    pub mic_mix_output_slot: String,
    pub mic_output_channels: Vec<u32>,
    pub default_channel_volume_cap_percent: u32,
    pub engine_settle_ms: u64,
    pub output_retry_count: u32,
    pub route_retry_count: u32,
    pub route_retry_delay_ms: u64,
    /// How often Matrix WIN slots are checked for a device that stopped running. 0 turns it off.
    pub slot_recovery_poll_ms: u64,
    pub mics: IndexMap<String, AudioMicConfig>,
    pub modes: IndexMap<String, AudioModeConfig>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputDriver {
    /// Matrix opens WDM exclusively, so it fails while another app uses the device.
    #[default]
    WDM,
    /// Shares the device but adds latency, and its names stop at 31 characters.
    MME,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioModeConfig {
    pub name: String,
    pub output_device_name: String,
    #[serde(default)]
    pub output_driver: OutputDriver,
    /// Id in `mics`; applying the mode also switches to this mic.
    pub mic: String,
    #[serde(default)]
    pub channel_volume_overrides: IndexMap<String, u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioMicConfig {
    pub name: String,
    /// Matrix input slot that holds the mic's device.
    pub input_slot: String,
    pub routes: Vec<MicRoute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicRoute {
    pub input_channel: u32,
    pub output_channel: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MqttConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub client_id: String,
    /// Root for command and confirmed-state topics for this PC.
    pub base_topic: String,
    pub discovery_prefix: String,
    pub reconnect_delay_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardConfig {
    pub enabled: bool,
    pub debounce_ms: u64,
}

/// Mutes the Discord microphone while Handy is listening, so dictation stays out of the call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictationMuteConfig {
    pub enabled: bool,
    /// Handy writes the start marker only while its own log level is debug.
    pub handy_log_path: PathBuf,
    /// Handy holds its log open, so the file is polled rather than watched.
    pub poll_ms: u64,
    /// Holds the mute past Handy's stop chime, which the microphone would otherwise pick up.
    pub unmute_delay_ms: u64,
    pub discord: DiscordConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordConfig {
    pub client_id: String,
    pub client_secret: String,
}

/// The doorbell card in SteamVR. go2rtc serves both streams of the same camera.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoorbellConfig {
    pub enabled: bool,
    /// `host:port` of the go2rtc API.
    pub go2rtc_address: String,
    /// Has frequent keyframes, so it shows first.
    pub quick_stream: String,
    /// Has more detail and takes over once it shows.
    pub sharp_stream: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VrChatRecoveryConfig {
    pub enabled: bool,
    pub start_watchdog_timeout_ms: u64,
    pub soft_recovery_watchdog_timeout_ms: u64,
    pub steam_path: String,
    pub steam_vr_app_id: String,
    pub oyasumi_vr_app_id: String,
    pub vr_chat_app_id: String,
    pub vr_chat_exit_wait_ms: u64,
    pub steam_vr_exit_wait_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardRecoveryConfig {
    pub enabled: bool,
    pub watchdog_timeout_ms: u64,
    /// Lets the interactive desktop and startup applications settle after logon.
    pub desktop_settle_ms: u64,
    pub matrix_ready_timeout_ms: u64,
    pub matrix_ready_retry_delay_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VrStackStartupConfig {
    pub steam_ready_timeout_ms: u64,
    /// Pause after starting Steam before sending it launch commands.
    pub steam_settle_ms: u64,
    pub steam_vr_ready_timeout_ms: u64,
    pub oyasumi_ready_timeout_ms: u64,
    pub vr_chat_join_timeout_ms: u64,
    pub retry_delay_ms: u64,
    pub max_launch_attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterConfig {
    pub enabled: bool,
    pub repo_url: String,
    pub branch: String,
    pub install_dir: PathBuf,
    pub check_every_minutes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// Paired Bluetooth device whose battery the taskbar strip shows while connected. Empty = off.
    pub taskbar_bluetooth_device: String,
    /// DJI Mic Control CLI the taskbar strip polls for the lav mic battery. Empty = off.
    pub dji_mic_command: String,
}

/// The kipfel desk panel's context card. `apps` maps a lowercased process name (no .exe) to the
/// app id the panel knows; a process absent from it shows no card. `hotkeys` is keyed by
/// "<appId>.<command>"; an empty string is unbound.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelContextConfig {
    pub enabled: bool,
    /// Its own listener: only this socket is reachable off-box, and only with the token.
    pub host: String,
    pub port: u16,
    /// Shared secret the panel backend presents on the socket. Empty = refuse all.
    pub token: String,
    pub apps: IndexMap<String, String>,
    pub hotkeys: IndexMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationConfig {
    pub enabled: bool,
    pub app_name: String,
}

/// `%APPDATA%\RaphiiWinUtils`, which holds the config, logs and state files.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_else(|| ".".into())).join("RaphiiWinUtils")
}

/// The defaults with `config.json` from `data_dir` merged over them. Objects merge key by key;
/// everything else, arrays included, replaces the default.
pub fn load(data_dir: &Path) -> Result<AppConfig> {
    let path = data_dir.join("config.json");
    let mut value: Value = serde_json::from_str(DEFAULTS)?;
    if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        let user = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .with_context(|| format!("Invalid JSON in {}", path.display()))?;
        merge(&mut value, user);
    }
    let mut config: AppConfig = serde_json::from_value(value)
        .with_context(|| format!("Invalid config in {}", path.display()))?;
    if config.dictation_mute.handy_log_path.as_os_str().is_empty() {
        config.dictation_mute.handy_log_path =
            PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default())
                .join("com.pais.handy/logs/handy.log");
    }
    Ok(config)
}

impl Default for AppConfig {
    fn default() -> Self {
        serde_json::from_str(DEFAULTS).expect("embedded defaults are valid")
    }
}

fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, over) => *base = over,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_user_values_over_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"matrix":{"port":7000},"audio":{"pollMs":1,"channels":[]},
                "audioModes":{"modes":{"tws":{"mic":"lav"}}},"panelContext":{"actions":{"a":"b"}}}"#,
        )
        .unwrap();
        let config = load(dir.path()).unwrap();
        assert_eq!(config.matrix.port, 7000);
        assert_eq!(config.matrix.stream_name, "Command1");
        assert!(config.audio.channels.is_empty());
        assert_eq!(config.audio_modes.modes["tws"].mic, "lav");
        assert_eq!(config.audio_modes.modes["tws"].name, "TWS");
        assert_eq!(config.audio_modes.modes.len(), 6);
        assert_eq!(
            config.audio_modes.modes["steam-link"].output_driver,
            OutputDriver::MME
        );
    }

    #[test]
    fn uses_the_defaults_without_a_config_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap().control.port, 17642);
    }
}
