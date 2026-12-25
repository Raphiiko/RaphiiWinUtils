//! Switches the Matrix main output and the routed mic.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::json;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::{Instant, sleep, timeout},
};

use super::channels::{ChannelVolumeService, apply_volume};
use crate::{
    config::{AppConfig, AudioMicConfig, AudioModeConfig, OutputDriver},
    logger::Logger,
    matrix::{
        MatrixLink, VbanClient, escape, is_device_present, is_same_device, name_for_driver,
        parse_slots,
    },
    types::{
        AudioModeEvent, AudioModes, MicSummary, ModeSummary, PolicyMode, RequestError,
        SavedAudioState, VolumePolicy, WindowsAudio,
    },
};

const PRE_SWITCH_VOLUME_WAIT: Duration = Duration::from_secs(1);
const OUTPUT_POLL_MS: u64 = 100;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const PENDING_MODE_TIMEOUT: Duration = Duration::from_secs(60);
const PENDING_MODE_RETRY_GAP: Duration = Duration::from_secs(5);

type Job = BoxFuture<'static, ()>;

pub struct AudioModeService {
    this: Weak<Self>,
    config: AppConfig,
    channels: Arc<ChannelVolumeService>,
    windows: Arc<dyn WindowsAudio>,
    matrix: Arc<dyn MatrixLink>,
    data_dir: PathBuf,
    log: Logger,
    jobs: mpsc::UnboundedSender<Job>,
    /// Every queued or running switch holds a clone.
    applying: Arc<()>,
    pending_mode: Mutex<Option<PendingMode>>,
    routed_mic: Mutex<Option<String>>,
    events: broadcast::Sender<AudioModeEvent>,
}

/// A mode whose output could not be selected.
#[derive(Clone)]
struct PendingMode {
    id: String,
    until: Instant,
    next_retry_at: Instant,
}

#[derive(Default)]
struct OutputDevice {
    driver: Option<String>,
    name: Option<String>,
}

impl AudioModeService {
    pub fn new(
        config: &AppConfig,
        channels: Arc<ChannelVolumeService>,
        windows: Arc<dyn WindowsAudio>,
        data_dir: PathBuf,
        log: &Logger,
    ) -> Arc<Self> {
        let matrix = Arc::new(VbanClient::new(&config.matrix));
        Self::with_matrix(config, channels, windows, matrix, data_dir, log)
    }

    pub(crate) fn with_matrix(
        config: &AppConfig,
        channels: Arc<ChannelVolumeService>,
        windows: Arc<dyn WindowsAudio>,
        matrix: Arc<dyn MatrixLink>,
        data_dir: PathBuf,
        log: &Logger,
    ) -> Arc<Self> {
        let (jobs, mut queue) = mpsc::unbounded_channel::<Job>();
        // Switches run here one by one, so a caller that goes away does not cut one short. The
        // inner task keeps a panic from ending the queue.
        tokio::spawn(async move {
            while let Some(job) = queue.recv().await {
                let _ = tokio::spawn(job).await;
            }
        });
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            config: config.clone(),
            channels,
            windows,
            matrix,
            data_dir,
            log: log.child("audio-modes"),
            jobs,
            applying: Arc::default(),
            pending_mode: Mutex::default(),
            routed_mic: Mutex::default(),
            events: broadcast::Sender::new(64),
        })
    }

    pub fn events(&self) -> broadcast::Receiver<AudioModeEvent> {
        self.events.subscribe()
    }

    pub fn is_applying(&self) -> bool {
        Arc::strong_count(&self.applying) > 1
    }

    /// A mode whose output could not be selected stays pending for a minute, so pressing it before
    /// the device has connected still takes effect once Windows shows the endpoint.
    pub async fn retry_pending_mode(&self, render_endpoints: &[String]) {
        let now = Instant::now();
        let Some(pending) = self.pending_mode.lock().unwrap().clone() else {
            return;
        };
        if self.is_applying() || now < pending.next_retry_at {
            return;
        }
        let id = &pending.id;
        if now > pending.until {
            *self.pending_mode.lock().unwrap() = None;
            self.log.info(
                "Gave up waiting for the audio mode output to connect",
                json!({"id": id}),
            );
            return;
        }
        let present = self.config.audio_modes.modes.get(id).is_some_and(|mode| {
            is_device_present(render_endpoints, &mode.output_device_name, driver(mode))
        });
        if !present {
            return;
        }

        self.log.info(
            "Audio mode output connected; applying the pending mode",
            json!({"id": id}),
        );
        if let Err(error) = self.apply_mode(id).await {
            // The failed switch started a new minute; the original one keeps counting.
            if let Some(current) = &mut *self.pending_mode.lock().unwrap()
                && current.id == *id
            {
                current.until = pending.until;
                current.next_retry_at = now + PENDING_MODE_RETRY_GAP;
            }
            self.log.warn(
                "Pending audio mode still could not be applied",
                json!({"id": id, "error": format!("{error:#}")}),
            );
        }
    }

    async fn enqueue<T: Send + 'static>(
        &self,
        operation: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let applying = self.applying.clone();
        let (done, result) = oneshot::channel();
        let job = async move {
            let value = operation.await;
            drop(applying);
            let _ = done.send(value);
        };
        let _ = self.jobs.send(Box::pin(job));
        result.await.context("The audio switch was aborted")?
    }

    async fn apply_mode_once(&self, id: &str) -> Result<ModeSummary> {
        let modes = &self.config.audio_modes;
        let mode = modes
            .modes
            .get(id)
            .ok_or_else(|| RequestError::UnknownMode(id.into()))?;
        let mic = modes
            .mics
            .get(&mode.mic)
            .with_context(|| format!("Audio mode {id} names an unknown mic: {}", mode.mic))?;
        let (caps, overrides) = volume_policies(&self.config, mode)?;
        let caps = self.channels.policies_that_need_apply(caps);

        *self.pending_mode.lock().unwrap() = None;
        // The caps are requested first, but slow ones do not hold up the output.
        let (capped, output) =
            futures_util::future::join(self.apply_caps(id, caps), self.apply_output(mode)).await;
        let (output_attempts, matrix_restarted) = match output {
            Ok(output) => output,
            Err(error) => {
                let now = Instant::now();
                *self.pending_mode.lock().unwrap() = Some(PendingMode {
                    id: id.into(),
                    until: now + PENDING_MODE_TIMEOUT,
                    next_retry_at: now,
                });
                if let Err(error) = capped {
                    self.log.warn(
                        "Pre-output volume policy failed after output switch failure",
                        json!({"id": id, "error": format!("{error:#}")}),
                    );
                }
                return Err(error);
            }
        };
        capped?;
        apply_volume(&*self.windows, overrides).await?;
        let route_attempts = self.switch_mic(&mode.mic, mic).await?;

        self.log.info(
            "Audio mode applied",
            json!({
                "id": id,
                "name": mode.name,
                "outputDeviceName": mode.output_device_name,
                "mic": mode.mic,
                "outputAttempts": output_attempts,
                "matrixRestarted": matrix_restarted,
                "routeAttempts": route_attempts
            }),
        );
        let summary = mode_summary(id, mode);
        let _ = self.events.send(AudioModeEvent::Mode(summary.clone()));
        Ok(summary)
    }

    async fn apply_mic_once(&self, id: &str) -> Result<MicSummary> {
        let mic = self
            .config
            .audio_modes
            .mics
            .get(id)
            .ok_or_else(|| RequestError::UnknownMic(id.into()))?;
        let route_attempts = self.switch_mic(id, mic).await?;
        self.log.info(
            "Audio mic applied",
            json!({
                "id": id,
                "name": mic.name,
                "inputSlot": mic.input_slot,
                "routeAttempts": route_attempts
            }),
        );
        let _ = self.events.send(AudioModeEvent::Mic(id.into()));
        Ok(mic_summary(id, mic))
    }

    async fn apply_caps(&self, id: &str, caps: Vec<VolumePolicy>) -> Result<()> {
        let mut apply = std::pin::pin!(apply_volume(&*self.windows, caps));
        if let Ok(result) = timeout(PRE_SWITCH_VOLUME_WAIT, &mut apply).await {
            return result;
        }
        self.log.warn(
            "Audio endpoint volume cap is slow; switching output while it continues",
            json!({"modeId": id, "waitMs": PRE_SWITCH_VOLUME_WAIT.as_millis() as u64}),
        );
        apply.await
    }

    /// The attempts it took, and whether Matrix was restarted.
    async fn apply_output(&self, mode: &AudioModeConfig) -> Result<(u32, bool)> {
        let modes = &self.config.audio_modes;
        let (slot, driver) = (&modes.main_output_slot, driver(mode));
        let device = matrix_device_name(mode);
        let command = format!(
            "Slot({slot}).Device.{driver} = \"{}\";Slot({slot}).Online = 1;",
            escape(&device)
        );
        let attempts = modes.output_retry_count.max(1);
        let mut attempt = 1;
        let actual = loop {
            self.matrix.send(&command).await?;
            let actual = self.wait_for_output(mode).await?;
            if is_output_selected(&actual, mode) {
                return Ok((attempt, attempt > 1));
            }
            if attempt >= attempts {
                break actual;
            }
            self.log.warn(
                "Matrix output switch did not take effect; restarting audio engine",
                json!({
                    "attempt": attempt,
                    "expectedDeviceName": device,
                    "expectedDriver": driver,
                    "actualDeviceName": actual.name,
                    "actualDriver": actual.driver
                }),
            );
            self.matrix.send("Command.Restart = 1;").await?;
            sleep(Duration::from_millis(modes.engine_settle_ms)).await;
            attempt += 1;
        };

        let report = actual.name.map_or("no response".into(), |name| {
            format!(
                "{} \"{name}\"",
                actual.driver.as_deref().unwrap_or("no driver")
            )
        });
        bail!(
            "Could not switch {slot} to {driver} \"{device}\" after {attempts} attempt(s); Matrix \
             reports {report}. RWU retries for {} s whenever Windows shows the device.",
            PENDING_MODE_TIMEOUT.as_secs()
        )
    }

    /// Polls until Matrix reports the mode's output, for at most `engineSettleMs`.
    async fn wait_for_output(&self, mode: &AudioModeConfig) -> Result<OutputDevice> {
        let modes = &self.config.audio_modes;
        let query = format!("Slot({}).Device = ?;", modes.main_output_slot);
        let mut actual = OutputDevice::default();
        for _ in 0..modes.engine_settle_ms.div_ceil(OUTPUT_POLL_MS).max(1) {
            sleep(Duration::from_millis(OUTPUT_POLL_MS)).await;
            let reply = self.matrix.request(&query, REQUEST_TIMEOUT).await?;
            let slot = parse_slots(&reply).unwrap_or_default().into_iter().next();
            actual = slot.map_or_else(OutputDevice::default, |slot| OutputDevice {
                driver: slot.driver,
                name: Some(slot.device),
            });
            if is_output_selected(&actual, mode) {
                break;
            }
        }
        Ok(actual)
    }

    /// Returns the attempts it took. On failure, routes the previous mic again, because each
    /// attempt removed its routes.
    async fn switch_mic(&self, id: &str, mic: &AudioMicConfig) -> Result<u32> {
        let routed = self.routed_mic.lock().unwrap().clone();
        let previous = routed.or_else(|| SavedAudioState::load(&self.data_dir).mic);
        let error = match self.route_mic(mic).await {
            Ok(attempts) => {
                *self.routed_mic.lock().unwrap() = Some(id.into());
                return Ok(attempts);
            }
            Err(error) => error,
        };

        if let Some(previous) = previous.filter(|previous| previous != id)
            && let Some(mic) = self.config.audio_modes.mics.get(&previous)
        {
            let rollback = self.route_mic(mic).await;
            *self.routed_mic.lock().unwrap() = rollback.is_ok().then(|| previous.clone());
            match rollback {
                Ok(_) => {
                    self.log.warn(
                        "Mic switch failed; routed the previous mic again",
                        json!({"failedMic": id, "previousMic": previous}),
                    );
                    let _ = self.events.send(AudioModeEvent::Mic(previous));
                }
                Err(error) => self.log.error(
                    "Mic switch failed and the previous mic could not be routed again",
                    json!({
                        "failedMic": id,
                        "previousMic": previous,
                        "error": format!("{error:#}")
                    }),
                ),
            }
        }
        Err(error)
    }

    async fn route_mic(&self, mic: &AudioMicConfig) -> Result<u32> {
        let modes = &self.config.audio_modes;
        // Matrix runs the commands of one packet in order, so the reset lands before the routes.
        let mut command = format!(
            "Output({}.OUT[{}]).Reset;",
            modes.mic_mix_output_slot,
            channel_range(&modes.mic_output_channels)?
        );
        for route in &mic.routes {
            let point = self.point(&mic.input_slot, route.input_channel, route.output_channel);
            command += &format!("{point}.dBGain = 0.0;{point}.Mute = 0;");
        }

        let mut failures = Vec::new();
        for attempt in 1..=modes.route_retry_count.max(1) {
            if attempt > 1 {
                sleep(Duration::from_millis(modes.route_retry_delay_ms)).await;
            }
            self.matrix.send(&command).await?;
            failures = self.verify_mic(mic).await?;
            if failures.is_empty() {
                if attempt > 1 {
                    self.log.info(
                        "Mic route verified after retry",
                        json!({"attempt": attempt, "mic": mic.name}),
                    );
                }
                return Ok(attempt);
            }
            self.log.warn(
                "Mic route verification failed; retrying",
                json!({"attempt": attempt, "mic": mic.name, "failures": failures}),
            );
        }
        Err(anyhow!(
            "Could not verify mic route for {}: {}",
            mic.name,
            json!(failures)
        ))
    }

    /// Checks every point any mic can use, and returns what is wrong.
    async fn verify_mic(&self, mic: &AudioMicConfig) -> Result<Vec<String>> {
        let modes = &self.config.audio_modes;
        let inputs: IndexSet<_> = modes
            .mics
            .values()
            .flat_map(|mic| {
                mic.routes
                    .iter()
                    .map(|r| (&mic.input_slot, r.input_channel))
            })
            .collect();
        let points: Vec<_> = inputs
            .into_iter()
            .flat_map(|(slot, input)| {
                let outputs = modes.mic_output_channels.iter();
                outputs.map(move |output| (slot, input, *output))
            })
            .collect();
        let query = points
            .iter()
            .map(|(slot, input, output)| {
                format!("{}.dBGain = ?;", self.point(slot, *input, *output))
            })
            .collect::<Vec<_>>()
            .join(" ");
        let gains = parse_gains(&self.matrix.request(&query, REQUEST_TIMEOUT).await?);

        let mut failures = Vec::new();
        for (slot, input, output) in points {
            let key = format!("{slot}[{input}]->{output}");
            let expected = *slot == mic.input_slot
                && mic
                    .routes
                    .iter()
                    .any(|r| (r.input_channel, r.output_channel) == (input, output));
            match gains.get(&self.point(slot, input, output)) {
                None if expected => failures.push(format!("{key} did not reply")),
                // A slot whose device is unplugged never replies, and it cannot feed the mic mix.
                None => {}
                Some(gain) if expected && gain.abs() > 0.05 => {
                    failures.push(format!("{key} expected 0.0 dB, got {gain:.1}"));
                }
                Some(gain) if !expected && *gain != f64::NEG_INFINITY => {
                    failures.push(format!("{key} expected removed, got {gain:.1}"));
                }
                Some(_) => {}
            }
        }
        Ok(failures)
    }

    fn point(&self, slot: &str, input: u32, output: u32) -> String {
        let mix = &self.config.audio_modes.mic_mix_output_slot;
        format!("Point({slot}[{input}],{mix}.OUT[{output}])")
    }
}

#[async_trait]
impl AudioModes for AudioModeService {
    fn list_modes(&self) -> Vec<ModeSummary> {
        let modes = self.config.audio_modes.modes.iter();
        modes.map(|(id, mode)| mode_summary(id, mode)).collect()
    }

    fn list_mics(&self) -> Vec<MicSummary> {
        let mics = self.config.audio_modes.mics.iter();
        mics.map(|(id, mic)| mic_summary(id, mic)).collect()
    }

    /// Switches the output and the mode's preferred mic.
    async fn apply_mode(&self, id: &str) -> Result<ModeSummary> {
        let (this, id) = (self.this.upgrade().context("Stopped")?, id.to_owned());
        self.enqueue(async move { this.apply_mode_once(&id).await })
            .await
    }

    /// Switches only the mic and leaves the output alone.
    async fn apply_mic(&self, id: &str) -> Result<MicSummary> {
        let (this, id) = (self.this.upgrade().context("Stopped")?, id.to_owned());
        self.enqueue(async move { this.apply_mic_once(&id).await })
            .await
    }
}

fn mode_summary(id: &str, mode: &AudioModeConfig) -> ModeSummary {
    ModeSummary {
        id: id.into(),
        name: mode.name.clone(),
        output_device_name: mode.output_device_name.clone(),
        mic: mode.mic.clone(),
    }
}

fn mic_summary(id: &str, mic: &AudioMicConfig) -> MicSummary {
    MicSummary {
        id: id.into(),
        name: mic.name.clone(),
        input_slot: mic.input_slot.clone(),
    }
}

/// The caps for before the output switch, and the mode's overrides for after it.
fn volume_policies(
    config: &AppConfig,
    mode: &AudioModeConfig,
) -> Result<(Vec<VolumePolicy>, Vec<VolumePolicy>)> {
    let policy = |endpoint: &str, volume_percent, mode| VolumePolicy {
        endpoint_name_contains: endpoint.into(),
        endpoint_id: None,
        volume_percent,
        mode,
        muted: None,
    };
    let cap = config.audio_modes.default_channel_volume_cap_percent;
    ensure!(
        cap <= 100,
        "audioModes.defaultChannelVolumeCapPercent must be between 0 and 100"
    );
    let channels = &config.audio.channels;
    let caps = channels
        .iter()
        .map(|channel| policy(&channel.endpoint_name_contains, cap, PolicyMode::Cap))
        .collect();
    let overrides = mode
        .channel_volume_overrides
        .iter()
        .map(|(name, percent)| {
            let channel = channels
                .iter()
                .find(|channel| channel.name.to_lowercase() == name.to_lowercase())
                .with_context(|| {
                    format!("Unknown audio channel in mode volume override: {name}")
                })?;
            ensure!(
                *percent <= 100,
                "audio mode channelVolumeOverrides.{name} must be between 0 and 100"
            );
            Ok(policy(
                &channel.endpoint_name_contains,
                *percent,
                PolicyMode::Set,
            ))
        })
        .collect::<Result<_>>()?;
    Ok((caps, overrides))
}

fn driver(mode: &AudioModeConfig) -> &'static str {
    match mode.output_driver {
        OutputDriver::WDM => "WDM",
        OutputDriver::MME => "MME",
    }
}

fn matrix_device_name(mode: &AudioModeConfig) -> String {
    name_for_driver(&mode.output_device_name, driver(mode))
}

fn is_output_selected(actual: &OutputDevice, mode: &AudioModeConfig) -> bool {
    let expected = matrix_device_name(mode);
    actual.driver.as_deref() == Some(driver(mode))
        && actual
            .name
            .as_ref()
            .is_some_and(|name| is_same_device(name, &expected))
}

fn channel_range(channels: &[u32]) -> Result<String> {
    let mut sorted = channels.to_vec();
    sorted.sort_unstable();
    let first = *sorted
        .first()
        .context("At least one mic output channel is required")?;
    let contiguous = sorted.iter().zip(first..).all(|(channel, i)| *channel == i);
    Ok(if contiguous && sorted.len() > 1 {
        format!("{first}..{}", sorted[sorted.len() - 1])
    } else {
        let channels: Vec<_> = sorted.iter().map(u32::to_string).collect();
        channels.join(",")
    })
}

fn parse_gains(reply: &str) -> IndexMap<String, f64> {
    let gains = Regex::new(r"(Point\([^)]*\))\.dBGain\s*=\s*([^;]+);").unwrap();
    gains
        .captures_iter(reply)
        .filter_map(|found| Some((found[1].to_owned(), found[2].trim().parse().ok()?)))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use tokio::sync::Semaphore;

    use super::*;
    use crate::{audio::channels::tests::FakeWindows, config::MicRoute};

    pub(crate) const DESKTOP: &str = "Point(WIN1.IN[1],VAIO1.OUT[1])";
    const LAV: &str = "Point(WIN7.IN[1],VAIO1.OUT[1])";
    const RESTART: &str = "Command.Restart = 1;";

    #[derive(Default)]
    pub(crate) struct FakeMatrix {
        pub state: Mutex<MatrixState>,
        pub trace: Arc<Mutex<Vec<String>>>,
    }

    #[derive(Default)]
    pub(crate) struct MatrixState {
        pub commands: Vec<String>,
        pub routed: BTreeSet<String>,
        pub device: String,
        pub driver: String,
        pub assignments: u32,
        pub unplugged: BTreeSet<String>,
        /// Matrix ignores a new output while this is false.
        pub cache_refreshed: bool,
        pub refresh_on_restart: bool,
        /// Answers the slot recovery's status query.
        pub status: String,
    }

    impl FakeMatrix {
        fn restarts(&self) -> usize {
            let state = self.state.lock().unwrap();
            state.commands.iter().filter(|c| *c == RESTART).count()
        }

        fn routed(&self) -> Vec<String> {
            self.state.lock().unwrap().routed.iter().cloned().collect()
        }
    }

    #[async_trait]
    impl MatrixLink for FakeMatrix {
        async fn send(&self, command: &str) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state.commands.push(command.into());
            if command == RESTART {
                state.cache_refreshed |= state.refresh_on_restart;
                return Ok(());
            }
            if command.contains(").Reset;") {
                state.routed.clear();
            }
            let points = Regex::new(r"(Point\([^)]+\))\.dBGain = 0\.0").unwrap();
            for point in points.captures_iter(command) {
                state.routed.insert(point[1].into());
            }
            let output = Regex::new(r#"Slot\(WIN1\.OUT\)\.Device\.(\w+) = "([^"]+)""#).unwrap();
            if let Some(output) = output.captures(command) {
                self.trace.lock().unwrap().push("output".into());
                state.assignments += 1;
                if state.cache_refreshed {
                    state.driver = output[1].into();
                    state.device = output[2].into();
                }
            }
            Ok(())
        }

        async fn request(&self, command: &str, _: Duration) -> Result<String> {
            let state = self.state.lock().unwrap();
            if command.contains(".Running = ?") {
                return Ok(state.status.clone());
            }
            if command.contains(".Device = ?") {
                let (driver, device) = (&state.driver, &state.device);
                return Ok(format!("Slot(WIN1.OUT).Device.{driver} = \"{device}\";"));
            }
            let points = Regex::new(r"(Point\(([^\[]+)[^)]+\))\.dBGain = \?;").unwrap();
            Ok(points
                .captures_iter(command)
                .filter(|point| !state.unplugged.contains(&point[2]))
                .map(|point| {
                    let routed = state.routed.contains(&point[1]);
                    format!(
                        "{}.dBGain = {};",
                        &point[1],
                        if routed { "0.0" } else { "-inf" }
                    )
                })
                .collect())
        }
    }

    pub(crate) struct Setup {
        pub config: AppConfig,
        pub windows: Arc<FakeWindows>,
        pub matrix: Arc<FakeMatrix>,
        data: tempfile::TempDir,
    }

    impl Setup {
        pub(crate) fn new() -> Self {
            let mut config = AppConfig::default();
            let modes = &mut config.audio_modes;
            modes.engine_settle_ms = 0;
            modes.route_retry_delay_ms = 0;
            modes.route_retry_count = 1;
            modes.output_retry_count = 2;
            modes.mic_output_channels = vec![1];
            let mic = |name: &str, slot: &str| AudioMicConfig {
                name: name.into(),
                input_slot: slot.into(),
                routes: vec![MicRoute {
                    input_channel: 1,
                    output_channel: 1,
                }],
            };
            modes.mics = [
                ("desktop".into(), mic("Desk Mic", "WIN1.IN")),
                ("lav".into(), mic("Lav", "WIN7.IN")),
            ]
            .into();
            let tws = AudioModeConfig {
                name: "TWS".into(),
                output_device_name: "Nothing Ear".into(),
                output_driver: OutputDriver::WDM,
                mic: "desktop".into(),
                channel_volume_overrides: IndexMap::new(),
            };
            modes.modes = [("tws".into(), tws)].into();

            let windows = Arc::new(FakeWindows::default());
            let matrix = FakeMatrix {
                trace: windows.trace.clone(),
                state: Mutex::new(MatrixState {
                    device: "Desktop Speakers".into(),
                    driver: "WDM".into(),
                    cache_refreshed: true,
                    refresh_on_restart: true,
                    ..Default::default()
                }),
            };
            Self {
                config,
                windows,
                matrix: Arc::new(matrix),
                data: tempfile::tempdir().unwrap(),
            }
        }

        fn tws(&mut self) -> &mut AudioModeConfig {
            &mut self.config.audio_modes.modes["tws"]
        }

        fn state(&self) -> std::sync::MutexGuard<'_, MatrixState> {
            self.matrix.state.lock().unwrap()
        }

        /// Matrix never selects the output, not even after a restart.
        pub(crate) fn stuck(self) -> Self {
            self.state().cache_refreshed = false;
            self.state().refresh_on_restart = false;
            self
        }

        pub(crate) fn services(&self) -> (Arc<ChannelVolumeService>, Arc<AudioModeService>) {
            let log = Logger::stderr();
            let channels = ChannelVolumeService::with_matrix(
                &self.config,
                self.windows.clone(),
                self.matrix.clone(),
                &log,
            );
            let modes = AudioModeService::with_matrix(
                &self.config,
                channels.clone(),
                self.windows.clone(),
                self.matrix.clone(),
                self.data.path().into(),
                &log,
            );
            (channels, modes)
        }

        fn service(&self) -> Arc<AudioModeService> {
            self.services().1
        }
    }

    fn drain(events: &mut broadcast::Receiver<AudioModeEvent>) -> Vec<String> {
        std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event {
                AudioModeEvent::Mode(mode) => format!("mode:{}:{}", mode.id, mode.mic),
                AudioModeEvent::Mic(id) => format!("mic:{id}"),
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn switches_the_output_without_a_restart() {
        let setup = Setup::new();
        let mode = setup.service().apply_mode("tws").await.unwrap();
        assert_eq!(mode.output_device_name, "Nothing Ear");
        assert_eq!(setup.state().device, "Nothing Ear");
        assert_eq!(setup.matrix.restarts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_matrix_when_a_new_output_is_not_in_its_device_cache() {
        let setup = Setup::new();
        setup.state().cache_refreshed = false;
        setup.service().apply_mode("tws").await.unwrap();
        assert_eq!(setup.state().device, "Nothing Ear");
        assert_eq!(setup.matrix.restarts(), 1);
        assert_eq!(setup.state().assignments, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn fails_when_matrix_cannot_select_the_output() {
        let setup = Setup::new().stuck();
        let service = setup.service();
        let mut events = service.events();
        let error = service.apply_mode("tws").await.unwrap_err().to_string();
        assert_eq!(
            error,
            "Could not switch WIN1.OUT to WDM \"Nothing Ear\" after 2 attempt(s); Matrix reports \
             WDM \"Desktop Speakers\". RWU retries for 60 s whenever Windows shows the device."
        );
        assert!(drain(&mut events).is_empty());
        assert!(setup.matrix.routed().is_empty(), "the mic is left alone");
    }

    #[tokio::test(start_paused = true)]
    async fn applies_overrides_only_after_the_output_is_selected() {
        let mut setup = Setup::new();
        setup.tws().channel_volume_overrides = [("Game".into(), 100)].into();
        setup.service().apply_mode("tws").await.unwrap();
        assert_eq!(
            *setup.windows.trace.lock().unwrap(),
            ["Cap", "output", "Set"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn publishes_only_after_the_output_and_mic_are_verified() {
        let setup = Setup::new();
        let service = setup.service();
        let mut events = service.events();
        setup.state().unplugged.insert("WIN1.IN".into());
        assert!(service.apply_mode("tws").await.is_err());
        assert!(drain(&mut events).is_empty());
        setup.state().unplugged.clear();
        service.apply_mode("tws").await.unwrap();
        assert_eq!(drain(&mut events), ["mode:tws:desktop"]);
    }

    #[tokio::test(start_paused = true)]
    async fn switches_the_output_while_a_slow_cap_continues() {
        let mut setup = Setup::new();
        setup.windows = Arc::new(FakeWindows {
            permits: Semaphore::new(0),
            ..Default::default()
        });
        let service = setup.service();
        let apply = tokio::spawn(async move { service.apply_mode("tws").await });
        sleep(Duration::from_secs(2)).await;
        assert_eq!(setup.state().device, "Nothing Ear");
        assert!(!apply.is_finished());
        assert!(
            setup.matrix.routed().is_empty(),
            "the mic waits for the cap"
        );
        setup.windows.permits.add_permits(1);
        apply.await.unwrap().unwrap();
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
    }

    #[tokio::test(start_paused = true)]
    async fn skips_caps_the_known_volumes_already_meet() {
        use crate::{audio::channels::tests::endpoint, types::AudioEvent};
        let setup = Setup::new();
        let (channels, modes) = setup.services();
        channels.start().unwrap();
        let quiet = setup.config.audio.channels.iter();
        let quiet = quiet.map(|c| endpoint(&c.endpoint_name_contains, 0.3));
        setup.windows.emit(AudioEvent::Snapshot(quiet.collect()));
        sleep(Duration::from_millis(50)).await;
        modes.apply_mode("tws").await.unwrap();
        assert!(setup.windows.batches.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn switches_a_wdm_output_to_the_same_device_through_mme() {
        let mut setup = Setup::new();
        setup.state().device = "Nothing Ear".into();
        setup.tws().output_driver = OutputDriver::MME;
        setup.service().apply_mode("tws").await.unwrap();
        assert_eq!(setup.state().driver, "MME");
        assert_eq!(
            setup.state().commands[0],
            r#"Slot(WIN1.OUT).Device.MME = "Nothing Ear";Slot(WIN1.OUT).Online = 1;"#
        );
        assert_eq!(setup.matrix.restarts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cuts_mme_names_to_31_characters() {
        let mut setup = Setup::new();
        setup.tws().output_driver = OutputDriver::MME;
        setup.tws().output_device_name = "Steam Link (Steam Streaming Speakers)".into();
        setup.service().apply_mode("tws").await.unwrap();
        assert_eq!(setup.state().device, "Steam Link (Steam Streaming Spe");
        assert_eq!(setup.matrix.restarts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn applies_a_failed_mode_once_its_output_appears_but_not_after_a_minute() {
        let setup = Setup::new().stuck();
        let service = setup.service();
        let present = ["Nothing Ear".to_owned()];
        assert!(service.apply_mode("tws").await.is_err());

        service
            .retry_pending_mode(&["Desktop Speakers".into()])
            .await;
        assert_eq!(setup.state().assignments, 2);

        setup.state().cache_refreshed = true;
        sleep(Duration::from_secs(61)).await;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, 2);

        setup.state().cache_refreshed = false;
        assert!(service.apply_mode("tws").await.is_err());
        setup.state().cache_refreshed = true;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().device, "Nothing Ear");
        let assignments = setup.state().assignments;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, assignments, "no longer pending");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_retry_waits_5_s_and_keeps_the_original_minute() {
        let setup = Setup::new().stuck();
        let service = setup.service();
        let present = ["Nothing Ear".to_owned()];
        assert!(service.apply_mode("tws").await.is_err());
        let failed_at = Instant::now();
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, 4);
        sleep(Duration::from_secs(4)).await;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, 4, "too early");
        sleep(Duration::from_secs(1)).await;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, 6);
        tokio::time::sleep_until(failed_at + Duration::from_secs(61)).await;
        service.retry_pending_mode(&present).await;
        assert_eq!(setup.state().assignments, 6, "gave up");
    }

    #[tokio::test(start_paused = true)]
    async fn switches_only_the_mic_and_a_mode_switches_back_to_its_own() {
        let setup = Setup::new();
        let service = setup.service();
        let mut events = service.events();
        service.apply_mode("tws").await.unwrap();
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
        service.apply_mic("lav").await.unwrap();
        assert_eq!(setup.matrix.routed(), [LAV]);
        assert_eq!(setup.state().assignments, 1);
        service.apply_mode("tws").await.unwrap();
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
        assert_eq!(
            drain(&mut events),
            ["mode:tws:desktop", "mic:lav", "mode:tws:desktop"]
        );
        for error in [
            service.apply_mic("nope").await.unwrap_err(),
            service.apply_mode("nope").await.unwrap_err(),
        ] {
            assert!(error.is::<RequestError>(), "{error}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn switches_a_mode_while_another_mics_device_is_unplugged() {
        let setup = Setup::new();
        let service = setup.service();
        setup.state().unplugged.insert("WIN7.IN".into());
        service.apply_mode("tws").await.unwrap();
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
        setup.state().unplugged.insert("WIN1.IN".into());
        let error = service.apply_mode("tws").await.unwrap_err().to_string();
        assert_eq!(
            error,
            r#"Could not verify mic route for Desk Mic: ["WIN1.IN[1]->1 did not reply"]"#
        );
    }

    #[tokio::test(start_paused = true)]
    async fn routes_the_previous_mic_again_when_the_new_one_never_replies() {
        let setup = Setup::new();
        let service = setup.service();
        let mut events = service.events();
        service.apply_mic("desktop").await.unwrap();
        setup.state().unplugged.insert("WIN7.IN".into());
        let error = service.apply_mic("lav").await.unwrap_err().to_string();
        assert!(error.starts_with("Could not verify mic route for Lav"));
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
        assert_eq!(drain(&mut events), ["mic:desktop", "mic:desktop"]);
    }

    #[tokio::test(start_paused = true)]
    async fn rolls_back_to_the_saved_mic_after_a_start() {
        let setup = Setup::new();
        let saved = SavedAudioState {
            mic: Some("desktop".into()),
            ..Default::default()
        };
        saved.save(setup.data.path()).unwrap();
        setup.state().unplugged.insert("WIN7.IN".into());
        assert!(setup.service().apply_mic("lav").await.is_err());
        assert_eq!(setup.matrix.routed(), [DESKTOP]);
    }

    #[tokio::test(start_paused = true)]
    async fn runs_switches_in_order_even_when_a_caller_goes_away() {
        let setup = Setup::new();
        let service = setup.service();
        let mut events = service.events();
        {
            let mode = service.apply_mode("tws");
            let _ = timeout(Duration::from_millis(1), mode).await;
        }
        assert!(service.is_applying());
        service.apply_mic("lav").await.unwrap();
        assert!(!service.is_applying());
        assert_eq!(drain(&mut events), ["mode:tws:desktop", "mic:lav"]);
    }

    #[test]
    fn caps_every_channel_before_and_overrides_after_the_switch() {
        let config = AppConfig::default();
        let modes = &config.audio_modes.modes;
        let (caps, overrides) = volume_policies(&config, &modes["headset"]).unwrap();
        assert_eq!(caps.len(), config.audio.channels.len());
        for (cap, channel) in caps.iter().zip(&config.audio.channels) {
            assert_eq!(cap.endpoint_name_contains, channel.endpoint_name_contains);
            assert_eq!((cap.volume_percent, cap.mode), (30, PolicyMode::Cap));
        }
        assert!(overrides.is_empty());

        let (_, overrides) = volume_policies(&config, &modes["beyond"]).unwrap();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].endpoint_name_contains, "Game Audio");
        assert_eq!(
            (overrides[0].volume_percent, overrides[0].mode),
            (100, PolicyMode::Set)
        );

        let mut unknown = modes["headset"].clone();
        unknown.channel_volume_overrides = [("Unknown".into(), 50)].into();
        let error = volume_policies(&config, &unknown).unwrap_err().to_string();
        assert!(error.contains("Unknown audio channel"));
    }

    #[test]
    fn formats_mic_channel_ranges() {
        assert_eq!(channel_range(&[2, 1, 3]).unwrap(), "1..3");
        assert_eq!(channel_range(&[1, 3]).unwrap(), "1,3");
        assert_eq!(channel_range(&[4]).unwrap(), "4");
        assert!(channel_range(&[]).is_err());
    }
}
