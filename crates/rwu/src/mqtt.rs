//! Bridges confirmed audio and VR recovery state to Home Assistant over MQTT. Commands and state
//! use different topics: a command only becomes published state after the switch succeeded.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use rumqttc::{AsyncClient, Event, EventLoop, LastWill, MqttOptions, Outgoing, Packet, QoS};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    config::MqttConfig,
    doorbell::Doorbell,
    logger::{Logger, now_iso},
    types::{
        AudioModeEvent, AudioModes, BeforeReboot, ChannelState, ChannelVolumes, LevelChange,
        SavedAudioState, VrAction, VrPhase, VrRecovery, VrRequestResult, VrStatus,
    },
};

const DEVICE_ID: &str = "raphiiwinutils_shirakami";
/// Takes `ring`, `person` and `hide`.
const DOORBELL: &str = "vr/doorbell/set";
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PACKET_BYTES: usize = 1024 * 1024;
/// Far more than one connect queues, so publishing does not wait for the network.
const QUEUE_LENGTH: usize = 1024;

/// Topic suffix, entity id and name of the recovery buttons.
const VR_BUTTONS: [(&str, &str, &str); 2] = [
    (
        "vr/recovery/soft/set",
        "steamvr_soft_recovery",
        "SteamVR soft recovery",
    ),
    ("vr/recovery/start/set", "start_vrchat", "Start VRChat"),
];

pub struct MqttSync {
    shared: Arc<Shared>,
    connection: Option<JoinHandle<()>>,
    commands: JoinHandle<()>,
    publisher: JoinHandle<()>,
}

struct Shared {
    config: MqttConfig,
    root: String,
    modes: Arc<dyn AudioModes>,
    channels: Arc<dyn ChannelVolumes>,
    vr: Arc<dyn VrRecovery>,
    log: Logger,
    /// `None` when MQTT is not configured.
    client: Option<AsyncClient>,
    connected: AtomicBool,
    /// Publishes handed to the client, to compare with `acked`.
    sent: AtomicU64,
    acked: watch::Sender<u64>,
    doorbell: mpsc::UnboundedSender<Doorbell>,
    work: mpsc::UnboundedSender<Work>,
}

enum Work {
    Connected {
        subscribe: bool,
    },
    HomeAssistantStarted,
    /// Publishes what is pending, and the given status, then answers once the broker has it all.
    Flush(Option<VrStatus>, oneshot::Sender<()>),
}

struct Command {
    topic: String,
    payload: String,
    retained: bool,
}

impl MqttSync {
    /// Runs without a broker when MQTT is not configured: the audio state is still saved, because
    /// the tray and the control API read the active mode from it.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        config: MqttConfig,
        data_dir: PathBuf,
        modes: Arc<dyn AudioModes>,
        mode_events: broadcast::Receiver<AudioModeEvent>,
        channels: Arc<dyn ChannelVolumes>,
        vr: Arc<dyn VrRecovery>,
        doorbell: mpsc::UnboundedSender<Doorbell>,
        log: &Logger,
    ) -> Self {
        let (work, work_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let channel_events = channels.subscribe();
        let vr_events = vr.subscribe();
        let (shared, event_loop) = Shared::new(config, modes, channels, vr, doorbell, log, work);

        let publisher = Publisher {
            shared: shared.clone(),
            state: SavedAudioState::load(&data_dir),
            data_dir,
            mode_events,
            channel_events,
            vr_events,
        };
        if event_loop.is_none() {
            shared.log.warn(
                "MQTT audio sync is disabled or missing broker credentials",
                Value::Null,
            );
        }
        Self {
            connection: event_loop
                .map(|event_loop| tokio::spawn(shared.clone().connection(event_loop, command_tx))),
            commands: tokio::spawn(shared.clone().commands(command_rx)),
            publisher: tokio::spawn(publisher.run(work_rx)),
            shared,
        }
    }

    /// Flushes pending state and disconnects. The clean disconnect keeps the broker from sending
    /// the last will, so a restart does not show the PC as unavailable.
    pub async fn stop(self) {
        self.commands.abort();
        self.shared.flush(None).await;
        self.publisher.abort();
        let Some(mut connection) = self.connection else {
            return;
        };
        if self.shared.connected.load(Ordering::SeqCst)
            && let Some(client) = &self.shared.client
            && client.disconnect().await.is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut connection).await;
        }
        connection.abort();
    }
}

impl Shared {
    fn new(
        config: MqttConfig,
        modes: Arc<dyn AudioModes>,
        channels: Arc<dyn ChannelVolumes>,
        vr: Arc<dyn VrRecovery>,
        doorbell: mpsc::UnboundedSender<Doorbell>,
        log: &Logger,
        work: mpsc::UnboundedSender<Work>,
    ) -> (Arc<Self>, Option<EventLoop>) {
        let mut shared = Self {
            root: config.base_topic.trim_matches('/').into(),
            config,
            modes,
            channels,
            vr,
            log: log.child("mqtt-audio"),
            client: None,
            connected: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            acked: watch::Sender::new(0),
            doorbell,
            work,
        };
        let config = &shared.config;
        let configured = config.enabled
            && ![&config.host, &config.username, &config.password]
                .iter()
                .any(|value| value.is_empty());
        let mut event_loop = None;
        if configured {
            let mut options = MqttOptions::new(&config.client_id, &config.host, config.port);
            options
                .set_credentials(&config.username, &config.password)
                .set_clean_session(false)
                .set_max_packet_size(MAX_PACKET_BYTES, MAX_PACKET_BYTES)
                .set_last_will(LastWill::new(
                    shared.topic("availability"),
                    "offline",
                    QoS::AtLeastOnce,
                    true,
                ));
            let (client, connection) = AsyncClient::new(options, QUEUE_LENGTH);
            shared.client = Some(client);
            event_loop = Some(connection);
        }
        (Arc::new(shared), event_loop)
    }

    fn topic(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.root)
    }

    /// Polls the connection and hands everything on, so nothing slow can hold up the protocol.
    async fn connection(
        self: Arc<Self>,
        mut event_loop: EventLoop,
        commands: mpsc::UnboundedSender<Command>,
    ) {
        let status_topic = format!("{}/status", self.config.discovery_prefix);
        let mut subscribed = false;
        loop {
            match event_loop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                    if !ack.session_present {
                        // The client drops unacknowledged publishes along with the old session.
                        self.acked.send_replace(self.sent.load(Ordering::SeqCst));
                    }
                    self.connected.store(true, Ordering::SeqCst);
                    self.log.info(
                        "Connected to MQTT broker",
                        json!({"host": self.config.host, "port": self.config.port}),
                    );
                    // A resumed session still has its subscriptions. Subscribing again would make the
                    // broker replay old audio commands over the current settings.
                    let subscribe = !(subscribed && ack.session_present);
                    subscribed = true;
                    let _ = self.work.send(Work::Connected { subscribe });
                }
                Ok(Event::Incoming(Packet::PubAck(_))) => {
                    self.acked.send_modify(|acked| *acked += 1);
                }
                Ok(Event::Incoming(Packet::Publish(message))) => {
                    let payload = String::from_utf8_lossy(&message.payload).into_owned();
                    if message.topic == status_topic {
                        if payload == "online" {
                            let _ = self.work.send(Work::HomeAssistantStarted);
                        }
                        continue;
                    }
                    let _ = commands.send(Command {
                        topic: message.topic,
                        payload,
                        retained: message.retain,
                    });
                }
                Ok(Event::Outgoing(Outgoing::Disconnect)) => return,
                Ok(_) => {}
                Err(error) => {
                    self.connected.store(false, Ordering::SeqCst);
                    self.log.warn(
                        "MQTT broker connection lost; reconnecting",
                        json!({"error": error.to_string()}),
                    );
                    tokio::time::sleep(Duration::from_millis(self.config.reconnect_delay_ms)).await;
                }
            }
        }
    }

    // ---- Commands ----

    /// Runs commands side by side, because a mode switch or recovery can take minutes. Each one
    /// starts in the order of arrival, so the audio services queue them in that order.
    async fn commands(self: Arc<Self>, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => running.push(self.handle(command)),
                    None => return,
                },
                Some(()) = running.next() => {}
            }
        }
    }

    async fn handle(&self, command: Command) {
        let Some(suffix) = command
            .topic
            .strip_prefix(&self.root)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return;
        };
        let payload = command.payload.trim();
        // Brokers replay retained messages to every new subscriber. An audio command describes a
        // wanted state, so it may replay; a VR command is an event and must not.
        if suffix.starts_with("vr/") {
            if command.retained {
                self.log.warn(
                    "Ignoring retained MQTT VR command",
                    json!({"topic": command.topic}),
                );
            } else if suffix == DOORBELL {
                match payload.parse() {
                    Ok(doorbell) => _ = self.doorbell.send(doorbell),
                    Err(_) => self.log.warn(
                        "Ignoring unknown MQTT doorbell command",
                        json!({"payload": payload}),
                    ),
                }
            } else {
                self.handle_recovery(suffix, payload).await;
            }
            return;
        }
        match suffix {
            "audio/mode/set" => {
                if !self
                    .modes
                    .list_modes()
                    .iter()
                    .any(|mode| mode.id == payload)
                {
                    self.log.warn(
                        "Ignoring unknown MQTT audio mode",
                        json!({"modeId": payload}),
                    );
                } else if let Err(error) = self.modes.apply_mode(payload).await {
                    self.log.error(
                        "Could not apply MQTT audio mode",
                        json!({"modeId": payload, "error": format!("{error:#}")}),
                    );
                }
            }
            "audio/mic/set" => {
                if !self.modes.list_mics().iter().any(|mic| mic.id == payload) {
                    self.log
                        .warn("Ignoring unknown MQTT audio mic", json!({"micId": payload}));
                } else if let Err(error) = self.modes.apply_mic(payload).await {
                    self.log.error(
                        "Could not apply MQTT audio mic",
                        json!({"micId": payload, "error": format!("{error:#}")}),
                    );
                }
            }
            _ => self.handle_volume(suffix, payload).await,
        }
    }

    async fn handle_volume(&self, suffix: &str, payload: &str) {
        let Some(channel) = self
            .channels
            .channel_names()
            .into_iter()
            .find(|channel| suffix == volume_suffix(channel, "set"))
        else {
            return;
        };
        let value = payload
            .parse::<f64>()
            .ok()
            .filter(|value| value.fract() == 0.0 && (0.0..=100.0).contains(value));
        let Some(value) = value else {
            self.log.warn(
                "Ignoring invalid MQTT volume",
                json!({"channel": channel, "payload": payload}),
            );
            return;
        };
        // The broker replays the last volume on every restart, which must not unmute a channel.
        let change = LevelChange {
            volume_percent: Some(value as u32),
            muted: None,
        };
        if let Err(error) = self.channels.set_level(&channel, change).await {
            self.log.error(
                "Could not apply MQTT volume",
                json!({"channel": channel, "value": value, "error": format!("{error:#}")}),
            );
        }
    }

    async fn handle_recovery(&self, suffix: &str, payload: &str) {
        let input: RecoveryInput = serde_json::from_str(payload).unwrap_or_default();
        let operation_id = input.operation_id.as_str().filter(|id| !id.is_empty());
        let ignore = |reason: &str| {
            self.log.warn(
                "Ignoring MQTT VR recovery command",
                json!({"topic": suffix, "operationId": operation_id, "reason": reason}),
            );
        };

        let result: VrRequestResult = match suffix {
            "vr/recovery/cancel/set" | "vr/recovery/hard/cancel/set" => {
                self.vr.cancel(operation_id, input.reason.as_str()).await
            }
            "vr/recovery/soft/set" if payload == "PRESS" => {
                self.vr.recover_last_instance(None).await
            }
            "vr/recovery/start/set" if payload == "PRESS" => self.vr.start_vrchat(None).await,
            _ => {
                let Some(id) = operation_id else {
                    return ignore("operation ID is required");
                };
                match suffix {
                    "vr/recovery/soft/set" => self.vr.recover_last_instance(Some(id.into())).await,
                    "vr/recovery/start/set" => self.vr.start_vrchat(Some(id.into())).await,
                    "vr/recovery/hard/set" => {
                        self.vr.hard_recover(id.into(), self.before_reboot()).await
                    }
                    "vr/recovery/hard/resume/set" => self.vr.resume_hard_recovery(id).await,
                    "vr/recovery/prepare/set" => {
                        let Ok(action) = serde_json::from_value::<VrAction>(input.action) else {
                            return ignore("unknown action");
                        };
                        self.vr.prepare(action, id).await
                    }
                    "vr/recovery/progress/set" => {
                        let phase = serde_json::from_value(input.phase)
                            .ok()
                            .filter(is_external_phase);
                        let completed = match input.state.as_str() {
                            Some("active") => Some(false),
                            Some("completed") => Some(true),
                            _ => None,
                        };
                        let (Some(phase), Some(completed)) = (phase, completed) else {
                            return ignore("unknown phase or state");
                        };
                        self.vr.report_external_phase(id, phase, completed).await
                    }
                    _ => return,
                }
            }
        };
        if !result.accepted {
            ignore(result.reason.as_deref().unwrap_or("not accepted"));
        }
    }

    fn before_reboot(&self) -> BeforeReboot {
        let (vr, work, log) = (self.vr.clone(), self.work.clone(), self.log.clone());
        Box::new(move || {
            async move {
                if !flush(&work, Some(vr.status())).await {
                    log.warn(
                        "MQTT did not confirm the status before the reboot",
                        Value::Null,
                    );
                }
                Ok(())
            }
            .boxed()
        })
    }

    async fn flush(&self, status: Option<VrStatus>) {
        flush(&self.work, status).await;
    }

    // ---- Publishing ----

    async fn subscribe(&self, topic: String) {
        if let Some(client) = &self.client {
            let _ = client.subscribe(topic, QoS::AtLeastOnce).await;
        }
    }

    /// Skipped while offline: connecting publishes everything again.
    async fn publish(&self, topic: String, payload: impl Into<Vec<u8>>) {
        if let Some(client) = &self.client
            && self.connected.load(Ordering::SeqCst)
        {
            self.sent.fetch_add(1, Ordering::SeqCst);
            let _ = client.publish(topic, QoS::AtLeastOnce, true, payload).await;
        }
    }

    async fn publish_recovery_status(&self, status: VrStatus) {
        let status = VrStatus {
            updated_at: now_iso(),
            ..status
        };
        self.publish(self.topic("vr/recovery/status"), json!(status).to_string())
            .await;
    }

    async fn wait_until_acked(&self) {
        let target = self.sent.load(Ordering::SeqCst);
        if self.connected.load(Ordering::SeqCst) {
            let _ = self
                .acked
                .subscribe()
                .wait_for(|acked| *acked >= target)
                .await;
        }
    }

    async fn subscribe_all(&self) {
        for suffix in [
            "audio/mode/set",
            "audio/mic/set",
            "vr/recovery/soft/set",
            "vr/recovery/start/set",
            "vr/recovery/hard/set",
            "vr/recovery/hard/resume/set",
            "vr/recovery/hard/cancel/set",
            "vr/recovery/cancel/set",
            "vr/recovery/prepare/set",
            "vr/recovery/progress/set",
            DOORBELL,
        ] {
            self.subscribe(self.topic(suffix)).await;
        }
        for channel in self.channels.channel_names() {
            self.subscribe(self.topic(&volume_suffix(&channel, "set")))
                .await;
        }
        self.subscribe(format!("{}/status", self.config.discovery_prefix))
            .await;
    }

    async fn publish_discovery(&self) {
        let prefix = self.config.discovery_prefix.trim_end_matches('/');
        let availability = json!({
            "topic": self.topic("availability"),
            "payload_available": "online",
            "payload_not_available": "offline"
        });
        let device = json!({
            "identifiers": [DEVICE_ID],
            "name": "Shirakami",
            "manufacturer": "Raphiiko",
            "model": "RaphiiWinUtils"
        });
        let modes: Vec<_> = self.modes.list_modes().into_iter().map(|m| m.id).collect();
        let mics: Vec<_> = self.modes.list_mics().into_iter().map(|m| m.id).collect();
        for (kind, name, options) in [("mode", "Audio mode", modes), ("mic", "Audio mic", mics)] {
            let payload = json!({
                "name": name,
                "unique_id": format!("{DEVICE_ID}_audio_{kind}"),
                "object_id": format!("shirakami_audio_{kind}"),
                "command_topic": self.topic(&format!("audio/{kind}/set")),
                "state_topic": self.topic(&format!("audio/{kind}/state")),
                "options": options,
                "retain": true,
                "qos": 1,
                "availability": availability,
                "device": device
            });
            let topic = format!("{prefix}/select/{DEVICE_ID}/audio_{kind}/config");
            self.publish(topic, payload.to_string()).await;
        }
        for (suffix, entity_id, name) in VR_BUTTONS {
            let payload = json!({
                "name": name,
                "unique_id": format!("{DEVICE_ID}_{entity_id}"),
                "object_id": format!("shirakami_{entity_id}"),
                "command_topic": self.topic(suffix),
                "payload_press": "PRESS",
                "retain": false,
                "qos": 1,
                "availability": availability,
                "device": device
            });
            let topic = format!("{prefix}/button/{DEVICE_ID}/{entity_id}/config");
            self.publish(topic, payload.to_string()).await;
        }
        // No availability: Home Assistant owns a hard recovery and must be able to read its status
        // while Windows reboots.
        let status = json!({
            "name": "VR recovery status",
            "unique_id": format!("{DEVICE_ID}_vr_recovery_status"),
            "object_id": "shirakami_vr_recovery_status",
            "state_topic": self.topic("vr/recovery/status"),
            "value_template": "{{ value_json.phase }}",
            "json_attributes_topic": self.topic("vr/recovery/status"),
            "device": device
        });
        let topic = format!("{prefix}/sensor/{DEVICE_ID}/vr_recovery_status/config");
        self.publish(topic, status.to_string()).await;
        // An empty payload deletes this unused entity from Home Assistant.
        let topic = format!("{prefix}/button/{DEVICE_ID}/recover_vrchat/config");
        self.publish(topic, "").await;
        for channel in self.channels.channel_names() {
            let slug = slug(&channel);
            let payload = json!({
                "name": format!("{channel} volume"),
                "unique_id": format!("{DEVICE_ID}_{slug}_volume"),
                "object_id": format!("shirakami_{slug}_volume"),
                "command_topic": self.topic(&volume_suffix(&channel, "set")),
                "state_topic": self.topic(&volume_suffix(&channel, "state")),
                "min": 0,
                "max": 100,
                "step": 1,
                "unit_of_measurement": "%",
                "mode": "slider",
                "retain": true,
                "qos": 1,
                "availability": availability,
                "device": device
            });
            let topic = format!("{prefix}/number/{DEVICE_ID}/{slug}_volume/config");
            self.publish(topic, payload.to_string()).await;
        }
    }
}

/// False when the broker did not confirm in time.
async fn flush(work: &mpsc::UnboundedSender<Work>, status: Option<VrStatus>) -> bool {
    let (done, flushed) = oneshot::channel();
    let _ = work.send(Work::Flush(status, done));
    matches!(
        tokio::time::timeout(FLUSH_TIMEOUT, flushed).await,
        Ok(Ok(()))
    )
}

/// The only task that publishes, so everything reaches the broker in one order.
struct Publisher {
    shared: Arc<Shared>,
    data_dir: PathBuf,
    state: SavedAudioState,
    mode_events: broadcast::Receiver<AudioModeEvent>,
    channel_events: broadcast::Receiver<ChannelState>,
    vr_events: broadcast::Receiver<VrStatus>,
}

impl Publisher {
    async fn run(mut self, mut work: mpsc::UnboundedReceiver<Work>) {
        loop {
            tokio::select! {
                event = next(&mut self.mode_events) => self.mode_changed(event).await,
                state = next(&mut self.channel_events) => self.volume_changed(state).await,
                status = next(&mut self.vr_events) => {
                    self.shared.publish_recovery_status(status).await;
                }
                Some(work) = work.recv() => match work {
                    Work::Connected { subscribe } => self.connected(subscribe).await,
                    Work::HomeAssistantStarted => self.announce().await,
                    Work::Flush(status, done) => {
                        self.publish_pending().await;
                        if let Some(status) = status {
                            self.shared.publish_recovery_status(status).await;
                        }
                        // Bounded, because the broker may be gone.
                        let acked = self.shared.wait_until_acked();
                        if tokio::time::timeout(FLUSH_TIMEOUT, acked).await.is_ok() {
                            let _ = done.send(());
                        }
                    }
                }
            }
        }
    }

    async fn connected(&self, subscribe: bool) {
        if subscribe {
            self.shared.subscribe_all().await;
        }
        self.announce().await;
        let status = self.shared.vr.status();
        self.shared.publish_recovery_status(status).await;
    }

    async fn announce(&self) {
        let shared = &self.shared;
        shared.publish_discovery().await;
        shared.publish(shared.topic("availability"), "online").await;
        self.publish_mode().await;
        for (channel, volume) in &self.state.channel_volumes {
            self.publish_volume(channel, *volume).await;
        }
        for state in shared.channels.list_states() {
            self.publish_volume(&state.channel_name, state.endpoint.volume_percent)
                .await;
        }
    }

    async fn publish_pending(&mut self) {
        for event in drain(&mut self.mode_events) {
            self.mode_changed(event).await;
        }
        for state in drain(&mut self.channel_events) {
            self.volume_changed(state).await;
        }
        for status in drain(&mut self.vr_events) {
            self.shared.publish_recovery_status(status).await;
        }
    }

    async fn mode_changed(&mut self, event: AudioModeEvent) {
        match event {
            AudioModeEvent::Mode(mode) => {
                self.state.mode = Some(mode.id);
                self.state.mic = Some(mode.mic);
                self.save();
                self.publish_mode().await;
            }
            AudioModeEvent::Mic(mic) => {
                self.state.mic = Some(mic.clone());
                self.save();
                self.shared
                    .publish(self.shared.topic("audio/mic/state"), mic)
                    .await;
            }
        }
    }

    async fn volume_changed(&mut self, state: ChannelState) {
        let volume = state.endpoint.volume_percent;
        self.state
            .channel_volumes
            .insert(state.channel_name.clone(), volume);
        self.save();
        self.publish_volume(&state.channel_name, volume).await;
    }

    /// The active mode and mic.
    async fn publish_mode(&self) {
        let shared = &self.shared;
        for (kind, id) in [("mode", &self.state.mode), ("mic", &self.state.mic)] {
            if let Some(id) = id {
                let topic = shared.topic(&format!("audio/{kind}/state"));
                shared.publish(topic, id.as_str()).await;
            }
        }
    }

    async fn publish_volume(&self, channel: &str, volume: u32) {
        let topic = self.shared.topic(&volume_suffix(channel, "state"));
        self.shared.publish(topic, volume.to_string()).await;
    }

    fn save(&self) {
        if let Err(error) = self.state.save(&self.data_dir) {
            self.shared.log.warn(
                "Could not save MQTT audio state",
                json!({"error": format!("{error:#}")}),
            );
        }
    }
}

async fn next<T: Clone>(events: &mut broadcast::Receiver<T>) -> T {
    loop {
        match events.recv().await {
            Ok(event) => return event,
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    }
}

fn drain<T: Clone>(events: &mut broadcast::Receiver<T>) -> Vec<T> {
    let mut drained = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => drained.push(event),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => return drained,
        }
    }
}

/// Values stay untyped, so one malformed field does not hide the others.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RecoveryInput {
    operation_id: Value,
    action: Value,
    reason: Value,
    phase: Value,
    state: Value,
}

/// The phases that Home Assistant runs itself.
fn is_external_phase(phase: &VrPhase) -> bool {
    matches!(
        phase,
        VrPhase::SettingAudioMode
            | VrPhase::TurningLighthousesOff
            | VrPhase::TurningLighthousesOn
            | VrPhase::TurningDeskMonitorsOff
    )
}

fn volume_suffix(channel: &str, kind: &str) -> String {
    format!("audio/volume/{}/{kind}", slug(channel))
}

/// Lowercase, with every run of other characters replaced by one hyphen.
fn slug(channel: &str) -> String {
    let mut slug = String::new();
    for character in channel.to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::HashMap, net::SocketAddr, sync::Mutex, time::Instant};

    use anyhow::{Result, bail};
    use async_trait::async_trait;
    use rumqttc::Request;
    use rumqttd::{Broker, Config, ConnectionSettings, RouterConfig, ServerSettings};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        config::AppConfig,
        types::{AppChannelRoute, Endpoint, MicSummary, ModeSummary},
    };

    pub(crate) const ROOT: &str = "raphiiwinutils/shirakami";

    /// The audio and recovery services, with the modes and channels of the default config.
    struct Fake {
        config: AppConfig,
        calls: Mutex<Vec<String>>,
        volumes: Mutex<Vec<ChannelState>>,
        status: Mutex<VrStatus>,
        mode_events: broadcast::Sender<AudioModeEvent>,
        channel_events: broadcast::Sender<ChannelState>,
        vr_events: broadcast::Sender<VrStatus>,
        doorbell: mpsc::UnboundedSender<Doorbell>,
        visits: Mutex<mpsc::UnboundedReceiver<Doorbell>>,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            let (doorbell, visits) = mpsc::unbounded_channel();
            Arc::new(Self {
                config: AppConfig::default(),
                calls: Mutex::default(),
                volumes: Mutex::default(),
                status: Mutex::default(),
                mode_events: broadcast::channel(16).0,
                channel_events: broadcast::channel(16).0,
                vr_events: broadcast::channel(16).0,
                doorbell,
                visits: Mutex::new(visits),
            })
        }

        fn call(&self, text: impl Into<String>) {
            self.calls.lock().unwrap().push(text.into());
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn accept(&self, text: impl Into<String>) -> VrRequestResult {
            self.call(text);
            VrRequestResult {
                accepted: true,
                operation_id: None,
                reason: None,
            }
        }

        fn set_status(&self, phase: VrPhase) {
            let status = VrStatus {
                phase,
                ..Default::default()
            };
            *self.status.lock().unwrap() = status.clone();
            let _ = self.vr_events.send(status);
        }
    }

    #[async_trait]
    impl AudioModes for Fake {
        fn list_modes(&self) -> Vec<ModeSummary> {
            let modes = &self.config.audio_modes.modes;
            modes
                .iter()
                .map(|(id, mode)| ModeSummary {
                    id: id.clone(),
                    name: mode.name.clone(),
                    output_device_name: mode.output_device_name.clone(),
                    mic: mode.mic.clone(),
                })
                .collect()
        }
        fn list_mics(&self) -> Vec<MicSummary> {
            let mics = &self.config.audio_modes.mics;
            mics.iter()
                .map(|(id, mic)| MicSummary {
                    id: id.clone(),
                    name: mic.name.clone(),
                    input_slot: mic.input_slot.clone(),
                })
                .collect()
        }
        async fn apply_mode(&self, id: &str) -> Result<ModeSummary> {
            self.call(format!("mode {id}"));
            match id {
                "beyond" => bail!("output is missing"),
                "steam-link" => std::future::pending().await,
                _ => {}
            }
            let mode = self.list_modes().into_iter().find(|m| m.id == id).unwrap();
            let _ = self.mode_events.send(AudioModeEvent::Mode(mode.clone()));
            Ok(mode)
        }
        async fn apply_mic(&self, id: &str) -> Result<MicSummary> {
            self.call(format!("mic {id}"));
            let _ = self.mode_events.send(AudioModeEvent::Mic(id.into()));
            Ok(self.list_mics().into_iter().find(|m| m.id == id).unwrap())
        }
    }

    #[async_trait]
    impl ChannelVolumes for Fake {
        fn list_states(&self) -> Vec<ChannelState> {
            self.volumes.lock().unwrap().clone()
        }
        fn subscribe(&self) -> broadcast::Receiver<ChannelState> {
            self.channel_events.subscribe()
        }
        fn channel_names(&self) -> Vec<String> {
            let channels = &self.config.audio.channels;
            channels.iter().map(|c| c.name.clone()).collect()
        }
        fn default_channel(&self) -> Option<String> {
            None
        }
        async fn set_level(&self, channel: &str, change: LevelChange) -> Result<()> {
            assert_eq!(change.muted, None);
            let volume_percent = change.volume_percent.unwrap();
            self.call(format!("{channel}={volume_percent}"));
            let _ = self
                .channel_events
                .send(channel_state(channel, volume_percent));
            Ok(())
        }
        async fn list_apps(&self) -> Result<Vec<AppChannelRoute>> {
            unimplemented!()
        }
        async fn set_app_channel(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn app_icon(&self, _: &str) -> Result<Option<Vec<u8>>> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl VrRecovery for Fake {
        fn status(&self) -> VrStatus {
            self.status.lock().unwrap().clone()
        }
        fn subscribe(&self) -> broadcast::Receiver<VrStatus> {
            self.vr_events.subscribe()
        }
        async fn prepare(&self, action: VrAction, id: &str) -> VrRequestResult {
            self.accept(format!("prepare {action:?} {id}"))
        }
        async fn report_external_phase(
            &self,
            id: &str,
            phase: VrPhase,
            completed: bool,
        ) -> VrRequestResult {
            self.accept(format!("report {id} {phase:?} {completed}"))
        }
        async fn start_vrchat(&self, id: Option<String>) -> VrRequestResult {
            self.accept(format!("start {id:?}"))
        }
        async fn recover_last_instance(&self, id: Option<String>) -> VrRequestResult {
            self.accept(format!("soft {id:?}"))
        }
        async fn hard_recover(&self, id: String, before: BeforeReboot) -> VrRequestResult {
            self.set_status(VrPhase::StoppingVrStack);
            self.set_status(VrPhase::RebootCommanded);
            before().await.unwrap();
            self.accept(format!("reboot {id}"))
        }
        async fn resume_hard_recovery(&self, id: &str) -> VrRequestResult {
            self.accept(format!("resume {id}"))
        }
        async fn cancel(&self, id: Option<&str>, reason: Option<&str>) -> VrRequestResult {
            self.accept(format!("cancel {id:?} {reason:?}"))
        }
    }

    fn channel_state(channel: &str, volume_percent: u32) -> ChannelState {
        ChannelState {
            channel_name: channel.into(),
            preset_patch: 1,
            endpoint: Endpoint {
                id: "e".into(),
                name: channel.into(),
                is_render: true,
                volume_scalar: f64::from(volume_percent) / 100.0,
                volume_percent,
                muted: false,
            },
            gain_db: 0.0,
            muted: false,
        }
    }

    pub(crate) fn config(port: u16) -> MqttConfig {
        MqttConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            password: "test-password".into(),
            reconnect_delay_ms: 300,
            ..AppConfig::default().mqtt
        }
    }

    fn command(suffix: &str, payload: &str, retained: bool) -> Command {
        Command {
            topic: format!("{ROOT}/{suffix}"),
            payload: payload.into(),
            retained,
        }
    }

    fn unconnected(fake: &Arc<Fake>) -> (Arc<Shared>, EventLoop) {
        let (work, _) = mpsc::unbounded_channel();
        let log = Logger::stderr();
        let (shared, event_loop) = Shared::new(
            config(1),
            fake.clone(),
            fake.clone(),
            fake.clone(),
            fake.doorbell.clone(),
            &log,
            work,
        );
        (shared, event_loop.unwrap())
    }

    /// A broker behind a proxy that can cut connections without a goodbye.
    pub(crate) struct TestBroker {
        pub(crate) broker: SocketAddr,
        proxy: SocketAddr,
        cut: Arc<Mutex<CancellationToken>>,
        /// Everything that clients sent through the proxy.
        sent: Arc<Mutex<Vec<u8>>>,
    }

    impl TestBroker {
        pub(crate) async fn start() -> Self {
            let free = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let broker = free.local_addr().unwrap();
            drop(free);
            let server = ServerSettings {
                name: "test".into(),
                listen: broker,
                tls: None,
                next_connection_delay_ms: 1,
                connections: ConnectionSettings {
                    connection_timeout_ms: 5000,
                    max_payload_size: 1024 * 1024,
                    max_inflight_count: 100,
                    auth: None,
                    external_auth: None,
                    dynamic_filters: true,
                },
            };
            let config = Config {
                router: RouterConfig {
                    max_connections: 10,
                    max_outgoing_packet_count: 200,
                    max_segment_size: 1024 * 1024,
                    max_segment_count: 10,
                    ..Default::default()
                },
                v4: Some(HashMap::from([("1".into(), server)])),
                ..Default::default()
            };
            std::thread::spawn(move || drop(Broker::new(config).start()));
            while TcpStream::connect(broker).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let proxy = listener.local_addr().unwrap();
            let cut = Arc::new(Mutex::new(CancellationToken::new()));
            let current = cut.clone();
            let sent = Arc::new(Mutex::new(Vec::new()));
            let record = sent.clone();
            tokio::spawn(async move {
                loop {
                    let (mut client, _) = listener.accept().await.unwrap();
                    let cut = current.lock().unwrap().clone();
                    let record = record.clone();
                    tokio::spawn(async move {
                        let mut server = TcpStream::connect(broker).await.unwrap();
                        let (mut from_client, mut to_client) = client.split();
                        let (mut from_server, mut to_server) = server.split();
                        let up = async {
                            let mut buffer = vec![0; 65536];
                            while let Ok(count @ 1..) = from_client.read(&mut buffer).await {
                                record.lock().unwrap().extend(&buffer[..count]);
                                to_server.write_all(&buffer[..count]).await.unwrap();
                            }
                        };
                        let down = tokio::io::copy(&mut from_server, &mut to_client);
                        tokio::select! { () = up => {}, _ = down => {}, () = cut.cancelled() => {} }
                    });
                }
            });
            Self {
                broker,
                proxy,
                cut,
                sent,
            }
        }

        /// Counts by a topic that appears in no other packet.
        fn subscriptions(&self) -> usize {
            let topic = format!("{ROOT}/vr/recovery/progress/set");
            let sent = self.sent.lock().unwrap();
            sent.windows(topic.len())
                .filter(|part| *part == topic.as_bytes())
                .count()
        }

        fn cut_connections(&self) {
            let mut cut = self.cut.lock().unwrap();
            cut.cancel();
            *cut = CancellationToken::new();
        }
    }

    type Messages = Arc<Mutex<Vec<(String, String, bool)>>>;

    /// Plays Home Assistant: sees every message and sends commands.
    pub(crate) struct Observer {
        client: AsyncClient,
        messages: Messages,
    }

    impl Observer {
        pub(crate) async fn connect(broker: &TestBroker, id: &str) -> Self {
            let options = MqttOptions::new(id, "127.0.0.1", broker.broker.port());
            let (client, mut event_loop) = AsyncClient::new(options, 100);
            client.subscribe("#", QoS::AtLeastOnce).await.unwrap();
            let messages = Messages::default();
            let seen = messages.clone();
            let (ready, subscribed) = oneshot::channel();
            let mut ready = Some(ready);
            tokio::spawn(async move {
                while let Ok(event) = event_loop.poll().await {
                    match event {
                        Event::Incoming(Packet::SubAck(_)) => {
                            let _ = ready.take().unwrap().send(());
                        }
                        Event::Incoming(Packet::Publish(message)) => {
                            let payload = String::from_utf8_lossy(&message.payload).into_owned();
                            let mut seen = seen.lock().unwrap();
                            seen.push((message.topic, payload, message.retain));
                        }
                        _ => {}
                    }
                }
            });
            subscribed.await.unwrap();
            Self { client, messages }
        }

        pub(crate) async fn send(&self, suffix: &str, payload: &str, retain: bool) {
            self.send_raw(&format!("{ROOT}/{suffix}"), payload, retain)
                .await;
        }

        async fn send_raw(&self, topic: &str, payload: &str, retain: bool) {
            self.client
                .publish(topic, QoS::AtLeastOnce, retain, payload)
                .await
                .unwrap();
        }

        pub(crate) fn payloads(&self, suffix: &str) -> Vec<String> {
            let messages = self.messages.lock().unwrap();
            messages
                .iter()
                .filter(|(topic, ..)| topic == &format!("{ROOT}/{suffix}"))
                .map(|(_, payload, _)| payload.clone())
                .collect()
        }

        fn clear(&self) {
            self.messages.lock().unwrap().clear();
        }
    }

    pub(crate) async fn until(what: &str, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out: {what}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn start(fake: &Arc<Fake>, port: u16, dir: &std::path::Path) -> MqttSync {
        MqttSync::start(
            config(port),
            dir.into(),
            fake.clone(),
            fake.mode_events.subscribe(),
            fake.clone(),
            fake.clone(),
            fake.doorbell.clone(),
            &Logger::stderr(),
        )
    }

    /// The fixture holds every packet Home Assistant expects after a connect with the default
    /// config.
    #[tokio::test]
    async fn connecting_sends_exactly_the_known_packets() {
        let fake = Fake::new();
        let (shared, mut event_loop) = unconnected(&fake);
        shared.connected.store(true, Ordering::SeqCst);
        let publisher = Publisher {
            shared,
            data_dir: PathBuf::new(),
            state: SavedAudioState {
                mode: Some("tws".into()),
                mic: Some("lav".into()),
                channel_volumes: [("Music".to_owned(), 12)].into_iter().collect(),
            },
            mode_events: fake.mode_events.subscribe(),
            channel_events: fake.channel_events.subscribe(),
            vr_events: fake.vr_events.subscribe(),
        };
        publisher.connected(true).await;
        event_loop.clean();
        let mut sent: Vec<Value> = event_loop
            .pending
            .into_iter()
            .map(|request| match request {
                Request::Subscribe(subscribe) => {
                    let filter = &subscribe.filters[0];
                    json!({"subscribe": filter.path, "qos": filter.qos as u8})
                }
                Request::Publish(publish) => json!({
                    "topic": publish.topic,
                    "payload": String::from_utf8_lossy(&publish.payload),
                    "qos": publish.qos as u8,
                    "retain": publish.retain
                }),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        let status = sent.last_mut().unwrap();
        let mut payload: Value = serde_json::from_str(status["payload"].as_str().unwrap()).unwrap();
        assert!(payload["updatedAt"].as_str().unwrap().ends_with('Z'));
        payload["updatedAt"] = json!("");
        status["payload"] = json!(payload.to_string());

        let expected: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/mqtt-discovery.json")).unwrap();
        assert_eq!(sent.len(), expected.len());
        for (sent, expected) in sent.iter().zip(&expected) {
            assert_eq!(sent, expected);
        }
    }

    #[tokio::test]
    async fn routes_recovery_commands() {
        let fake = Fake::new();
        let (shared, _event_loop) = unconnected(&fake);
        for (suffix, payload) in [
            ("vr/recovery/soft/set", "PRESS"),
            ("vr/recovery/soft/set", r#"{"operationId":"s"}"#),
            ("vr/recovery/start/set", "PRESS"),
            ("vr/recovery/start/set", r#"{"operationId":"v"}"#),
            ("vr/recovery/hard/resume/set", r#"{"operationId":"h"}"#),
            (
                "vr/recovery/prepare/set",
                r#"{"operationId":"p","action":"soft-recover"}"#,
            ),
            (
                "vr/recovery/progress/set",
                r#"{"operationId":"p","phase":"setting-audio-mode","state":"active"}"#,
            ),
            (
                "vr/recovery/progress/set",
                r#"{"operationId":"p","phase":"turning-lighthouses-on","state":"completed"}"#,
            ),
            ("vr/recovery/cancel/set", ""),
            (
                "vr/recovery/hard/cancel/set",
                r#"{"operationId":"h","reason":"late"}"#,
            ),
            // Everything below is ignored.
            ("vr/recovery/soft/set", "press"),
            ("vr/recovery/start/set", r#"{"operationId":""}"#),
            ("vr/recovery/hard/set", "PRESS"),
            ("vr/recovery/hard/set", r#"{"operationId":4}"#),
            ("vr/recovery/hard/resume/set", "{}"),
            (
                "vr/recovery/prepare/set",
                r#"{"operationId":"p","action":"dance"}"#,
            ),
            ("vr/recovery/prepare/set", r#"{"action":"start"}"#),
            (
                "vr/recovery/progress/set",
                r#"{"operationId":"p","phase":"completed","state":"active"}"#,
            ),
            (
                "vr/recovery/progress/set",
                r#"{"operationId":"p","phase":"setting-audio-mode","state":"x"}"#,
            ),
            ("vr/recovery/unknown", r#"{"operationId":"p"}"#),
        ] {
            shared.handle(command(suffix, payload, false)).await;
        }
        assert_eq!(
            fake.calls(),
            [
                "soft None",
                r#"soft Some("s")"#,
                "start None",
                r#"start Some("v")"#,
                "resume h",
                "prepare SoftRecover p",
                "report p SettingAudioMode false",
                "report p TurningLighthousesOn true",
                "cancel None None",
                r#"cancel Some("h") Some("late")"#,
            ]
        );
    }

    #[tokio::test]
    async fn replays_retained_audio_commands_but_no_vr_commands() {
        let fake = Fake::new();
        let (shared, _event_loop) = unconnected(&fake);
        for (suffix, payload) in [
            ("vr/recovery/soft/set", "PRESS"),
            ("vr/recovery/start/set", "PRESS"),
            ("vr/recovery/hard/set", r#"{"operationId":"h"}"#),
            ("vr/recovery/hard/resume/set", r#"{"operationId":"h"}"#),
            ("vr/recovery/hard/cancel/set", r#"{"operationId":"h"}"#),
            ("vr/recovery/cancel/set", r#"{"operationId":"h"}"#),
            (
                "vr/recovery/prepare/set",
                r#"{"operationId":"p","action":"start"}"#,
            ),
            (DOORBELL, "ring"),
            ("audio/mode/set", "tws"),
            ("audio/mic/set", "lav"),
            ("audio/volume/music/set", "30"),
        ] {
            shared.handle(command(suffix, payload, true)).await;
        }
        assert_eq!(fake.calls(), ["mode tws", "mic lav", "Music=30"]);
        assert!(fake.visits.lock().unwrap().try_recv().is_err());
    }

    #[tokio::test]
    async fn passes_doorbell_visits_on() {
        let fake = Fake::new();
        let (shared, _event_loop) = unconnected(&fake);
        for payload in ["ring", "nonsense", "person", " hide "] {
            shared.handle(command(DOORBELL, payload, false)).await;
        }
        let mut visits = fake.visits.lock().unwrap();
        for expected in [Doorbell::Ring, Doorbell::Person, Doorbell::Hide] {
            assert_eq!(visits.try_recv(), Ok(expected));
        }
        assert!(visits.try_recv().is_err());
    }

    #[tokio::test]
    async fn ignores_unknown_modes_and_invalid_volumes() {
        let fake = Fake::new();
        let (shared, _event_loop) = unconnected(&fake);
        for (suffix, payload) in [
            ("audio/mode/set", "nope"),
            ("audio/mic/set", "nope"),
            ("audio/volume/nope/set", "5"),
            ("audio/volume/music/set", ""),
            ("audio/volume/music/set", "101"),
            ("audio/volume/music/set", "-1"),
            ("audio/volume/music/set", "1.5"),
            ("audio/volume/music/set", "NaN"),
            ("audio/volume/music/set", " 100.0 "),
        ] {
            shared.handle(command(suffix, payload, false)).await;
        }
        assert_eq!(fake.calls(), ["Music=100"]);
    }

    #[test]
    fn slugs_channel_names() {
        assert_eq!(slug("Music"), "music");
        assert_eq!(slug("Voice & Chat 2!"), "voice-chat-2-");
    }

    #[tokio::test]
    async fn saves_the_audio_state_without_a_broker() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        let sync = MqttSync::start(
            AppConfig::default().mqtt,
            dir.path().into(),
            fake.clone(),
            fake.mode_events.subscribe(),
            fake.clone(),
            fake.clone(),
            fake.doorbell.clone(),
            &Logger::stderr(),
        );
        let mode = fake.apply_mode("tws").await.unwrap();
        until("the mode is saved", || {
            SavedAudioState::load(dir.path()).mic == Some(mode.mic.clone())
        })
        .await;
        fake.apply_mic("lav").await.unwrap();
        let change = LevelChange {
            volume_percent: Some(21),
            muted: None,
        };
        fake.set_level("Music", change).await.unwrap();
        // Stopping writes what is still queued.
        sync.stop().await;
        let saved = SavedAudioState::load(dir.path());
        assert_eq!(saved.mode.as_deref(), Some("tws"));
        assert_eq!(saved.mic.as_deref(), Some("lav"));
        assert_eq!(saved.channel_volumes["Music"], 21);
    }

    #[tokio::test]
    async fn publishes_a_mode_once_and_only_after_it_applied() {
        let broker = TestBroker::start().await;
        let observer = Observer::connect(&broker, "observer").await;
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        let sync = start(&fake, broker.proxy.port(), dir.path());
        until("the first status", || {
            !observer.payloads("vr/recovery/status").is_empty()
        })
        .await;
        assert!(observer.payloads("audio/mode/state").is_empty());

        // The switch to steam-link never finishes, and must not hold up what comes after it.
        observer.send("audio/mode/set", "steam-link", false).await;
        observer.send("audio/mode/set", "beyond", false).await;
        observer
            .send("audio/mode/set", "desk-speakers", false)
            .await;
        observer.send("audio/volume/music/set", "33", false).await;
        until("the volume", || {
            observer.payloads("audio/volume/music/state") == ["33"]
        })
        .await;
        sync.stop().await;
        assert_eq!(
            fake.calls(),
            [
                "mode steam-link",
                "mode beyond",
                "mode desk-speakers",
                "Music=33"
            ]
        );
        // The observer sees this after everything the stop flushed.
        observer.send("end", "", false).await;
        until("the end", || !observer.payloads("end").is_empty()).await;
        assert_eq!(observer.payloads("audio/mode/state"), ["desk-speakers"]);
        assert_eq!(observer.payloads("audio/mic/state").len(), 1);
        // A clean stop leaves the availability alone.
        assert_eq!(observer.payloads("availability"), ["online"]);
    }

    #[tokio::test]
    async fn replays_commands_and_reconnects() {
        let broker = TestBroker::start().await;
        let observer = Observer::connect(&broker, "observer").await;
        observer.send("audio/mode/set", "tws", true).await;
        observer.send("vr/recovery/soft/set", "PRESS", true).await;
        until("the retained commands", || {
            observer.payloads("vr/recovery/soft/set").len() == 1
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        *fake.volumes.lock().unwrap() = vec![channel_state("Game", 44)];
        let sync = start(&fake, broker.proxy.port(), dir.path());
        until("the mode is applied", || fake.calls() == ["mode tws"]).await;
        until("the mode state", || {
            observer.payloads("audio/mode/state") == ["tws"]
        })
        .await;
        until("the known volume", || {
            observer.payloads("audio/volume/game/state") == ["44"]
        })
        .await;

        assert_eq!(broker.subscriptions(), 1);

        observer.clear();
        broker.cut_connections();
        until("the last will", || {
            observer.payloads("availability") == ["offline"]
        })
        .await;
        // The session outlives the connection, so the broker keeps this one.
        observer.send("audio/mic/set", "lav", false).await;
        until("the command sent while away", || {
            fake.calls() == ["mode tws", "mic lav"]
        })
        .await;
        until("the return", || {
            observer.payloads("availability") == ["offline", "online"]
        })
        .await;
        until("the status", || {
            observer.payloads("vr/recovery/status").len() == 1
        })
        .await;
        // A real broker answers a repeated subscription with the retained mode; rumqttd does not.
        assert_eq!(broker.subscriptions(), 1);

        observer.clear();
        observer
            .send_raw("homeassistant/status", "offline", false)
            .await;
        observer
            .send_raw("homeassistant/status", "online", false)
            .await;
        until("everything again", || {
            observer.payloads("audio/volume/game/state") == ["44"]
        })
        .await;
        assert_eq!(observer.payloads("availability"), ["online"]);
        let messages = observer.messages.lock().unwrap().clone();
        let configs = messages.iter().filter(|m| m.0.ends_with("/config"));
        assert_eq!(configs.count(), 11);
        sync.stop().await;
    }

    #[tokio::test]
    async fn flushes_the_status_before_a_reboot() {
        let broker = TestBroker::start().await;
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        let sync = start(&fake, broker.proxy.port(), dir.path());
        let observer = Observer::connect(&broker, "observer").await;
        until("the first status", || {
            !observer.payloads("vr/recovery/status").is_empty()
        })
        .await;
        observer
            .send("vr/recovery/hard/set", r#"{"operationId":"h"}"#, false)
            .await;
        until("the reboot", || fake.calls() == ["reboot h"]).await;
        let sent = sync.shared.sent.load(Ordering::SeqCst);
        assert_eq!(*sync.shared.acked.borrow(), sent, "the broker has it all");

        // Whoever connects after the reboot command finds the final status retained.
        let late = Observer::connect(&broker, "late").await;
        until("the retained status", || {
            !late.payloads("vr/recovery/status").is_empty()
        })
        .await;
        let status = &late.payloads("vr/recovery/status")[0];
        assert!(status.contains("reboot-commanded"), "{status}");
        sync.stop().await;
    }

    #[tokio::test]
    async fn stops_while_the_broker_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let taken = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = taken.local_addr().unwrap().port();
        drop(taken);
        let fake = Fake::new();
        let sync = start(&fake, port, dir.path());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let start = Instant::now();
        sync.stop().await;
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
