//! VB-Audio Matrix over VBAN-TEXT: the UDP client and the recovery of slots that stopped running.

use std::{
    collections::HashMap,
    io::ErrorKind,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::json;
use tokio::{
    net::UdpSocket,
    sync::watch,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};

use crate::{
    audio::{channels::ChannelVolumeService, modes::AudioModeService},
    config::{AppConfig, MatrixConfig},
    logger::Logger,
};

const HEADER_BYTES: usize = 28;
const MAX_TEXT_BYTES: usize = 1436;
const FIRST_RETRY_MS: u64 = 2_000;
const MAX_RETRY_MS: u64 = 30_000;
const MIN_RESTART_GAP_MS: u64 = 30_000;
const MAX_MME_NAME_LENGTH: usize = 31;

/// `VbanClient` implements it, tests fake it.
#[async_trait]
pub trait MatrixLink: Send + Sync {
    async fn send(&self, command: &str) -> Result<()>;
    /// The reply, or an empty string when none came in time. Matrix answers every query of one
    /// packet in one packet.
    async fn request(&self, command: &str, timeout: Duration) -> Result<String>;
}

pub struct VbanClient {
    config: MatrixConfig,
    frame: AtomicU32,
}

impl VbanClient {
    pub fn new(config: &MatrixConfig) -> Self {
        Self {
            config: config.clone(),
            frame: AtomicU32::new(0),
        }
    }

    fn packet(&self, command: &str) -> Result<Vec<u8>> {
        ensure!(
            command.len() <= MAX_TEXT_BYTES,
            "VBAN-TEXT command is too long: {} bytes",
            command.len()
        );
        let mut packet = vec![0; HEADER_BYTES];
        packet[..8].copy_from_slice(b"VBAN\x52\x00\x00\x10");
        for (target, byte) in packet[8..24]
            .iter_mut()
            .zip(self.config.stream_name.bytes())
        {
            *target = byte;
        }
        let frame = self.frame.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        packet[24..].copy_from_slice(&frame.to_le_bytes());
        packet.extend(command.as_bytes());
        Ok(packet)
    }

    async fn transmit(&self, command: &str) -> Result<UdpSocket> {
        let packet = self.packet(command)?;
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket
            .send_to(&packet, (self.config.host.as_str(), self.config.port))
            .await?;
        Ok(socket)
    }
}

#[async_trait]
impl MatrixLink for VbanClient {
    async fn send(&self, command: &str) -> Result<()> {
        self.transmit(command).await.map(drop)
    }

    async fn request(&self, command: &str, wait: Duration) -> Result<String> {
        let socket = self.transmit(command).await?;
        let mut buffer = vec![0; 65_536];
        let receive = async {
            loop {
                match socket.recv(&mut buffer).await {
                    // Windows reports a closed port this way. Matrix may still be starting.
                    Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                    result => return result,
                }
            }
        };
        let Ok(length) = timeout(wait, receive).await else {
            return Ok(String::new());
        };
        let text = buffer[..length?].get(HEADER_BYTES..).unwrap_or_default();
        Ok(String::from_utf8_lossy(text).into_owned())
    }
}

/// Whether Matrix answers two device queries in a row for `slot`.
pub async fn is_ready(config: &MatrixConfig, slot: &str) -> bool {
    let client = VbanClient::new(config);
    let query = format!("Slot({slot}).Device.WDM = ?;");
    for _ in 0..2 {
        match client.request(&query, Duration::from_millis(750)).await {
            Ok(reply) if reply.contains(".Device.WDM") => {}
            _ => return false,
        }
    }
    true
}

pub(crate) fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The part in brackets is the driver device name, including the "2-" index that tells two
/// identical adapters apart. The text before it is a user-editable label.
pub(crate) fn is_same_device(actual: &str, expected: &str) -> bool {
    fn device_name(endpoint: &str) -> Option<String> {
        let (_, device) = endpoint
            .trim_end()
            .strip_suffix(')')?
            .rsplit_once('(')
            .filter(|(_, device)| !device.is_empty() && !device.contains(')'))?;
        Some(device.trim().to_lowercase())
    }
    actual == expected || device_name(actual).is_some_and(|a| Some(a) == device_name(expected))
}

/// The device name as Matrix knows it: MME names stop at 31 characters.
pub(crate) fn name_for_driver(device: &str, driver: &str) -> String {
    match driver {
        "MME" => device.chars().take(MAX_MME_NAME_LENGTH).collect(),
        _ => device.to_owned(),
    }
}

pub(crate) fn is_device_present(endpoints: &[String], device: &str, driver: &str) -> bool {
    let expected = name_for_driver(device, driver);
    endpoints.iter().any(|name| match driver {
        "MME" => name.starts_with(&expected),
        _ => is_same_device(name, &expected),
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Slot {
    pub name: String,
    pub driver: Option<String>,
    pub device: String,
    pub running: bool,
}

pub(crate) fn parse_slots(reply: &str) -> Result<Vec<Slot>> {
    static DEVICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"Slot\(([^)]+)\)\.Device(?:\.(\w+))?\s*=\s*("(?:\\.|[^"])*")"#).unwrap()
    });
    static RUNNING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Slot\(([^)]+)\)\.Running\s*=\s*(\d)").unwrap());

    let mut slots = IndexMap::<&str, Slot>::new();
    for found in DEVICE.captures_iter(reply) {
        let slot = slots.entry(found.get(1).unwrap().as_str()).or_default();
        slot.driver = found.get(2).map(|driver| driver.as_str().to_owned());
        slot.device = serde_json::from_str(&found[3])
            .with_context(|| format!("Invalid Matrix device name {}", &found[3]))?;
    }
    for found in RUNNING.captures_iter(reply) {
        let slot = slots.entry(found.get(1).unwrap().as_str()).or_default();
        slot.running = &found[2] == "1";
    }
    Ok(slots
        .into_iter()
        .map(|(name, slot)| Slot {
            name: name.to_owned(),
            ..slot
        })
        .collect())
}

#[derive(Debug, Default)]
struct Stalled {
    attempts: u32,
    next_attempt_at: u64,
}

#[derive(Debug, PartialEq)]
enum Action {
    Reassign(Slot, u32),
    Restart(Slot),
    Recovered(Slot),
}

/// Plans one check; times are in milliseconds. A slot gets one tick of grace, because slots stop
/// briefly while the engine restarts. An output whose device Windows does not show is left alone.
/// An output that Windows shows gets one engine restart per stall, because a restart interrupts
/// every slot.
fn plan(
    slots: Vec<Slot>,
    endpoints: &[String],
    stalled: &mut HashMap<String, Stalled>,
    now: u64,
    last_restart_at: Option<u64>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut restart = None;

    for slot in slots {
        if slot.device.is_empty() || slot.running {
            let state = stalled.remove(&slot.name);
            if slot.running && state.is_some_and(|state| state.attempts > 0) {
                actions.push(Action::Recovered(slot));
            }
            continue;
        }

        let is_output = slot.name.ends_with(".OUT");
        let driver = slot.driver.as_deref().unwrap_or("WDM");
        if is_output && !is_device_present(endpoints, &slot.device, driver) {
            stalled.remove(&slot.name);
            continue;
        }

        let Some(state) = stalled.get_mut(&slot.name) else {
            let first = Stalled {
                attempts: 0,
                next_attempt_at: now + FIRST_RETRY_MS,
            };
            stalled.insert(slot.name, first);
            continue;
        };
        if now < state.next_attempt_at {
            continue;
        }

        let backoff = (FIRST_RETRY_MS << state.attempts.min(4)).min(MAX_RETRY_MS);
        state.attempts += 1;
        state.next_attempt_at = now + backoff;
        let may_restart = last_restart_at.is_none_or(|at| now - at >= MIN_RESTART_GAP_MS);
        if is_output && state.attempts == 2 && may_restart {
            restart.get_or_insert(Action::Restart(slot));
        } else {
            actions.push(Action::Reassign(slot, state.attempts));
        }
    }

    if restart.is_some() {
        actions.retain(|action| matches!(action, Action::Recovered(_)));
        actions.extend(restart);
    }
    actions
}

/// Matrix keeps a slot's device name after the device disappears, but never reopens it when it
/// returns. This re-assigns such slots, restarts the engine for an output Windows shows again, and
/// retries a mode that waits for its output. Stops when dropped.
pub struct SlotRecovery {
    _task: JoinSet<()>,
}

impl SlotRecovery {
    pub fn start(
        config: &AppConfig,
        modes: Arc<AudioModeService>,
        channels: Arc<ChannelVolumeService>,
        log: &Logger,
    ) -> Self {
        let mut task = JoinSet::new();
        let poll = Duration::from_millis(config.audio_modes.slot_recovery_poll_ms);
        if !poll.is_zero() {
            let recovery = Recovery {
                matrix: Arc::new(VbanClient::new(&config.matrix)),
                modes,
                endpoints: channels.render_endpoint_names(),
                log: log.child("matrix-recovery"),
                stalled: HashMap::new(),
                last_restart_at: None,
                started: Instant::now(),
            };
            task.spawn(recovery.run(poll));
        }
        Self { _task: task }
    }
}

struct Recovery {
    matrix: Arc<dyn MatrixLink>,
    modes: Arc<AudioModeService>,
    endpoints: watch::Receiver<Vec<String>>,
    log: Logger,
    stalled: HashMap<String, Stalled>,
    last_restart_at: Option<u64>,
    started: Instant,
}

impl Recovery {
    async fn run(mut self, poll: Duration) {
        let mut ticks = interval_at(Instant::now() + poll, poll);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                changed = self.endpoints.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    // A device that just came back skips the remaining backoff.
                    for state in self.stalled.values_mut() {
                        state.next_attempt_at = 0;
                    }
                }
            }
            if let Err(error) = self.tick().await {
                self.log.warn(
                    "Matrix slot check failed",
                    json!({"error": format!("{error:#}")}),
                );
            }
        }
    }

    async fn tick(&mut self) -> Result<()> {
        if self.modes.is_applying() {
            return Ok(());
        }
        let endpoints = self.endpoints.borrow().clone();
        self.modes.retry_pending_mode(&endpoints).await;
        if self.modes.is_applying() {
            return Ok(());
        }

        let query = ["IN", "OUT"]
            .iter()
            .flat_map(|direction| (1..=8).map(move |index| format!("WIN{index}.{direction}")))
            .map(|slot| format!("Slot({slot}).Device = ?; Slot({slot}).Running = ?;"))
            .collect::<Vec<_>>()
            .join(" ");
        let reply = self
            .matrix
            .request(&query, Duration::from_millis(500))
            .await?;
        // A switch that started meanwhile makes the reply stale: acting on it could undo the switch.
        if self.modes.is_applying() {
            return Ok(());
        }
        let now = self.started.elapsed().as_millis() as u64;
        let slots = parse_slots(&reply)?;
        for action in plan(
            slots,
            &endpoints,
            &mut self.stalled,
            now,
            self.last_restart_at,
        ) {
            self.act(action, now).await?;
        }
        Ok(())
    }

    async fn act(&mut self, action: Action, now: u64) -> Result<()> {
        let meta =
            |slot: &Slot| json!({"slot": slot.name, "driver": slot.driver, "device": slot.device});
        match action {
            Action::Recovered(slot) => {
                self.log.info("Matrix slot is running again", meta(&slot));
            }
            Action::Restart(slot) => {
                self.log.warn(
                    "Matrix slot still not running; restarting audio engine",
                    meta(&slot),
                );
                self.last_restart_at = Some(now);
                self.matrix.send("Command.Restart = 1;").await?;
            }
            Action::Reassign(slot, attempt) => {
                let Some(driver) = &slot.driver else {
                    return Ok(());
                };
                let mut meta = meta(&slot);
                meta["attempt"] = attempt.into();
                self.log
                    .info("Matrix slot is not running; re-assigning its device", meta);
                let (name, device) = (&slot.name, escape(&slot.device));
                self.matrix
                    .send(&format!(
                        "Slot({name}).Device.{driver} = \"{device}\";Slot({name}).Online = 1;"
                    ))
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::sleep;

    use super::*;
    use crate::{
        audio::{
            channels::tests::endpoint,
            modes::tests::{DESKTOP, Setup},
        },
        types::AudioEvent,
    };

    fn slot(name: &str, driver: &str, device: &str) -> Slot {
        Slot {
            name: name.into(),
            driver: Some(driver.into()),
            device: device.into(),
            running: false,
        }
    }

    fn kinds(actions: Vec<Action>) -> Vec<&'static str> {
        let kind = |action| match action {
            Action::Reassign(..) => "reassign",
            Action::Restart(_) => "restart",
            Action::Recovered(_) => "recovered",
        };
        actions.into_iter().map(kind).collect()
    }

    #[test]
    fn accepts_a_renamed_endpoint_label_but_not_a_different_device() {
        let configured = "In Ear Monitors (2- USB-C to 3.5mm Headphone Jack Adapter)";
        for (actual, same) in [
            (
                "Headphones (2- USB-C to 3.5mm Headphone Jack Adapter)",
                true,
            ),
            (
                "Bigscreen Beyond (USB-C to 3.5mm Headphone Jack Adapter)",
                false,
            ),
            ("Headset (3- Arctis Nova Pro Wireless)", false),
        ] {
            assert_eq!(is_same_device(actual, configured), same, "{actual}");
        }
        assert!(is_same_device("Nothing Ear", "Nothing Ear"));
        assert!(is_same_device("A (Ear (3))", "A (Ear (3))"));
        assert!(!is_same_device("B (Ear (3))", "A (Ear (3))"));
    }

    #[test]
    fn matches_cut_mme_names_with_the_full_windows_endpoint() {
        let full = "Steam Link (Steam Streaming Speakers)";
        let present = |endpoint: &str, name| is_device_present(&[endpoint.into()], name, "MME");
        assert!(present(full, full));
        assert!(present(full, "Steam Link (Steam Streaming Spe"));
        assert!(!present(
            "Steam Link (Input) (Steam Streaming Speakers)",
            full
        ));
    }

    #[test]
    fn parses_a_slot_status_reply() {
        let slots = parse_slots(concat!(
            r#"Slot(WIN1.OUT).Device.MME = "Headphones (Nothing Ear (a))";Slot(WIN1.OUT).Running = 1;"#,
            r#"Slot(WIN5.IN).Device.WDM = "VD Input (Virtual Desktop Audio)";Slot(WIN5.IN).Running = 0;"#,
            r#"Slot(WIN2.OUT).Device = "";Slot(WIN2.OUT).Running = 0;"#
        ))
        .unwrap();
        let mut output = slot("WIN1.OUT", "MME", "Headphones (Nothing Ear (a))");
        output.running = true;
        let input = slot("WIN5.IN", "WDM", "VD Input (Virtual Desktop Audio)");
        let empty = Slot {
            name: "WIN2.OUT".into(),
            ..Default::default()
        };
        assert_eq!(slots, [output, input, empty]);
    }

    #[test]
    fn reassigns_a_returned_output_restarts_once_and_reports_recovery() {
        let mut stalled = HashMap::new();
        let mut check = |now, endpoints: &[&str], running| {
            let mut slot = slot("WIN1.OUT", "WDM", "Bigscreen Beyond (USB-C)");
            slot.running = running;
            let endpoints: Vec<_> = endpoints.iter().map(|name| name.to_string()).collect();
            kinds(plan(vec![slot], &endpoints, &mut stalled, now, None))
        };
        let present = ["Bigscreen Beyond (USB-C)"];
        assert!(check(0, &[], false).is_empty(), "an absent output stays");
        assert!(check(0, &present, false).is_empty(), "grace tick");
        assert_eq!(check(2_000, &present, false), ["reassign"]);
        assert!(check(3_000, &present, false).is_empty(), "backoff");
        assert_eq!(check(4_000, &present, false), ["restart"]);
        assert_eq!(check(8_000, &present, false), ["reassign"], "one restart");
        assert_eq!(check(9_000, &present, true), ["recovered"]);
        assert!(stalled.is_empty());
    }

    #[test]
    fn reassigns_an_input_without_restarting() {
        let mut stalled = HashMap::new();
        let input = slot("WIN3.IN", "WDM", "Beyond Mic (2- Beyond)");
        let actions = [0, 2_000, 4_000, 8_000]
            .into_iter()
            .flat_map(|now| plan(vec![input.clone()], &[], &mut stalled, now, None));
        assert_eq!(kinds(actions.collect()), ["reassign"; 3]);
    }

    #[test]
    fn a_restart_replaces_other_actions_and_keeps_its_distance_from_the_last_one() {
        let output = slot("WIN1.OUT", "WDM", "Ear");
        let input = slot("WIN3.IN", "WDM", "Mic");
        let run = |last_restart_at| {
            let mut stalled = HashMap::new();
            for name in ["WIN1.OUT", "WIN3.IN"] {
                let state = Stalled {
                    attempts: 1,
                    next_attempt_at: 0,
                };
                stalled.insert(name.to_owned(), state);
            }
            let slots = vec![input.clone(), output.clone()];
            kinds(plan(
                slots,
                &["Ear".into()],
                &mut stalled,
                40_000,
                last_restart_at,
            ))
        };
        assert_eq!(run(None), ["restart"]);
        assert_eq!(run(Some(10_000)), ["restart"]);
        assert_eq!(run(Some(10_001)), ["reassign", "reassign"]);
    }

    fn recovery(setup: &Setup) -> (Recovery, Arc<ChannelVolumeService>, Arc<AudioModeService>) {
        let (channels, modes) = setup.services();
        channels.start().unwrap();
        let recovery = Recovery {
            matrix: setup.matrix.clone(),
            modes: modes.clone(),
            endpoints: channels.render_endpoint_names(),
            log: Logger::stderr(),
            stalled: HashMap::new(),
            last_restart_at: None,
            started: Instant::now(),
        };
        (recovery, channels, modes)
    }

    #[tokio::test(start_paused = true)]
    async fn polls_and_reassigns_a_stalled_slot() {
        let setup = Setup::new();
        setup.matrix.state.lock().unwrap().status =
            r#"Slot(WIN3.IN).Device.WDM = "Mic \"A\"";Slot(WIN3.IN).Running = 0;"#.into();
        let (recovery, ..) = recovery(&setup);
        let _task = JoinSet::from_iter([recovery.run(Duration::from_secs(2))]);
        sleep(Duration::from_millis(4_500)).await;
        assert_eq!(
            setup.matrix.state.lock().unwrap().commands,
            [r#"Slot(WIN3.IN).Device.WDM = "Mic \"A\"";Slot(WIN3.IN).Online = 1;"#]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn applies_a_pending_mode_as_soon_as_windows_shows_its_output() {
        use crate::types::AudioModes;
        let setup = Setup::new().stuck();
        let (recovery, _channels, modes) = recovery(&setup);
        let _task = JoinSet::from_iter([recovery.run(Duration::from_secs(1_000))]);
        assert!(modes.apply_mode("tws").await.is_err());
        setup.matrix.state.lock().unwrap().cache_refreshed = true;
        let connected = AudioEvent::Snapshot(vec![endpoint("Nothing Ear", 0.5)]);
        setup.windows.emit(connected);
        sleep(Duration::from_secs(1)).await;
        let state = setup.matrix.state.lock().unwrap();
        assert_eq!(state.device, "Nothing Ear");
        assert!(state.routed.contains(DESKTOP));
    }

    fn config(port: u16) -> MatrixConfig {
        MatrixConfig {
            port,
            ..AppConfig::default().matrix
        }
    }

    #[tokio::test]
    async fn speaks_vban_text_and_survives_a_closed_port() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let answer = async {
            let mut packets = Vec::new();
            for _ in 0..4 {
                let mut buffer = [0; 1_500];
                let (length, from) = server.recv_from(&mut buffer).await.unwrap();
                packets.push(buffer[..length].to_vec());
                let mut reply = vec![0; HEADER_BYTES];
                reply.extend(b"Slot(0).Device.WDM = \"Ready\";");
                server.send_to(&reply, from).await.unwrap();
            }
            packets
        };
        let client = VbanClient::new(&config(port));
        let wait = Duration::from_secs(5);
        let ask = async {
            for _ in 0..2 {
                let reply = client.request("Slot(0).Device.WDM = ?;", wait).await;
                assert_eq!(reply.unwrap(), "Slot(0).Device.WDM = \"Ready\";");
            }
            assert!(is_ready(&config(port), "0").await);
        };
        let (packets, ()) = tokio::join!(answer, ask);
        assert_eq!(&packets[0][..8], b"VBAN\x52\0\0\x10");
        assert_eq!(&packets[0][8..24], b"Command1\0\0\0\0\0\0\0\0");
        assert_eq!(packets[0][24..28], [1, 0, 0, 0]);
        assert_eq!(packets[1][24..28], [2, 0, 0, 0]);
        assert_eq!(&packets[0][28..], b"Slot(0).Device.WDM = ?;");

        drop(server);
        let wait = Duration::from_millis(50);
        assert_eq!(
            client.request("Slot(0).Device = ?;", wait).await.unwrap(),
            ""
        );
        assert!(client.send(&"x".repeat(1_437)).await.is_err());
    }

    #[tokio::test]
    #[ignore = "asks the Matrix on this PC; changes nothing"]
    async fn reads_the_main_output_from_matrix() {
        let client = VbanClient::new(&config(6980));
        let query = "Slot(WIN1.OUT).Device = ?; Slot(WIN1.OUT).Running = ?; \
                     Point(WIN1.IN[1],VAIO1.OUT[1]).dBGain = ?;";
        let reply = client.request(query, Duration::from_millis(750)).await;
        let reply = reply.unwrap();
        println!("{reply}");
        assert_eq!(parse_slots(&reply).unwrap()[0].name, "WIN1.OUT");
    }
}
