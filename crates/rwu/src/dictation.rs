//! Mutes the Discord microphone while Handy is listening.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, sleep_until},
};
use tokio_util::sync::CancellationToken;

use crate::{
    config::DictationMuteConfig,
    discord::{AuthorizationRequired, DiscordVoice},
    logger::Logger,
    types::{DictationControl, write_atomic},
};

const RECONNECT_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq)]
enum DictationEvent {
    Start,
    Stop,
}

/// Handy has no event API. These are the log lines it writes on every dictation.
fn parse_line(line: &str) -> Option<DictationEvent> {
    if line.contains("TranscribeAction::start called") {
        Some(DictationEvent::Start)
    } else if line.contains("TranscribeAction::stop called")
        || line.contains("Initiating operation cancellation")
    {
        Some(DictationEvent::Stop)
    } else {
        None
    }
}

/// Reads what Handy appends to its log.
struct HandyLog {
    path: PathBuf,
    /// `None` until the file was seen.
    offset: Option<u64>,
    /// The line still being written.
    remainder: Vec<u8>,
}

impl HandyLog {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: None,
            remainder: Vec::new(),
        }
    }

    /// The events since the last call. The first call only finds the end of the file, which holds
    /// days of past dictations.
    fn read_events(&mut self) -> io::Result<Vec<DictationEvent>> {
        let mut file = match File::open(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.offset = None;
                return Ok(Vec::new());
            }
            file => file?,
        };
        let size = file.metadata()?.len();
        let offset = match self.offset {
            Some(offset) if offset <= size => offset,
            // Handy truncated its log.
            Some(_) => {
                self.remainder.clear();
                0
            }
            None => {
                self.remainder.clear();
                size
            }
        };
        file.seek(SeekFrom::Start(offset))?;
        let read = file.read_to_end(&mut self.remainder)?;
        self.offset = Some(offset + read as u64);

        let end = self.remainder.iter().rposition(|&byte| byte == b'\n');
        let lines: Vec<u8> = self
            .remainder
            .drain(..end.map_or(0, |end| end + 1))
            .collect();
        Ok(String::from_utf8_lossy(&lines)
            .lines()
            .filter_map(parse_line)
            .collect())
    }
}

pub struct DictationMute {
    config: DictationMuteConfig,
    data_dir: PathBuf,
    log: Logger,
    /// The dashboard's toggle. Survives a service restart.
    wanted: AtomicBool,
    connected: AtomicBool,
    /// This service set the mute, so it has to undo it.
    muted: AtomicBool,
    running: Mutex<Option<Running>>,
}

struct Running {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    /// Tells the task that `wanted` changed; answered when it acted on it.
    toggled: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

impl DictationMute {
    pub fn new(config: DictationMuteConfig, data_dir: PathBuf, log: &Logger) -> Arc<Self> {
        let wanted = std::fs::read(data_dir.join("dictation-mute-state.json"))
            .ok()
            .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
            .and_then(|state| state["enabled"].as_bool());
        Arc::new(Self {
            config,
            data_dir,
            log: log.child("dictation-mute"),
            wanted: AtomicBool::new(wanted.unwrap_or(true)),
            connected: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            running: Mutex::new(None),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let discord = &self.config.discord;
        if !self.config.enabled {
            self.log.info("Dictation mute disabled", Value::Null);
        } else if discord.client_id.is_empty() || discord.client_secret.is_empty() {
            self.log.warn(
                "Dictation mute needs a Discord client id and secret in config.json",
                Value::Null,
            );
        } else {
            let voice = DiscordVoice::new(discord.clone(), self.data_dir.clone(), &self.log);
            self.start_with(voice);
        }
    }

    fn start_with(self: &Arc<Self>, mut discord: DiscordVoice) {
        let cancel = CancellationToken::new();
        let (toggled, mut toggles) = mpsc::unbounded_channel();
        // Read here, so a dictation right after the start is not taken for a past one.
        let mut handy = HandyLog::new(self.config.handy_log_path.clone());
        let _ = handy.read_events();
        self.log.info(
            "Watching Handy log",
            json!({"path": self.config.handy_log_path, "pollMs": self.config.poll_ms}),
        );
        let (this, stop) = (self.clone(), cancel.clone());
        let task = tokio::spawn(async move {
            stop.run_until_cancelled(this.run(&mut discord, handy, &mut toggles))
                .await;
            // An update restarts the service, so a mute left behind here would outlive the
            // dictation.
            this.unmute(&mut discord).await;
            this.connected.store(false, SeqCst);
        });
        *self.running.lock().unwrap() = Some(Running {
            cancel,
            task,
            toggled,
        });
    }

    /// Undoes a mute this service set.
    pub async fn stop(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(running) = running {
            running.cancel.cancel();
            let _ = running.task.await;
        }
    }

    /// Handles one thing at a time, so a fast start and stop cannot read the mute state while it
    /// changes. Can be cancelled at any await.
    async fn run(
        &self,
        discord: &mut DiscordVoice,
        mut handy: HandyLog,
        toggles: &mut mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    ) {
        let mut poll = interval(Duration::from_millis(self.config.poll_ms.max(1)));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut reconnect_at = None;
        let mut unmute_at: Option<Instant> = None;
        self.connect(discord, &mut reconnect_at).await;
        loop {
            self.connected.store(discord.is_ready(), SeqCst);
            tokio::select! {
                _ = poll.tick() => {
                    let events = handy.read_events().unwrap_or_else(|error| {
                        self.log.warn("Failed to read Handy log", json!({"error": error.to_string()}));
                        Vec::new()
                    });
                    for event in events {
                        match event {
                            DictationEvent::Start => {
                                // A dictation that starts inside the unmute delay keeps the mute.
                                unmute_at = None;
                                if self.wanted.load(SeqCst) {
                                    self.connect(discord, &mut reconnect_at).await;
                                    self.mute(discord).await;
                                }
                            }
                            // Handy plays its stop chime after the recording ends, and the
                            // microphone picks it up.
                            DictationEvent::Stop => if self.muted.load(SeqCst) {
                                let delay = Duration::from_millis(self.config.unmute_delay_ms);
                                unmute_at.get_or_insert_with(|| Instant::now() + delay);
                            }
                        }
                    }
                }
                () = at(unmute_at) => {
                    unmute_at = None;
                    self.unmute(discord).await;
                }
                () = at(reconnect_at) => {
                    reconnect_at = None;
                    self.connect(discord, &mut reconnect_at).await;
                }
                Some(done) = toggles.recv() => {
                    if self.wanted.load(SeqCst) {
                        self.connect(discord, &mut reconnect_at).await;
                    } else {
                        unmute_at = None;
                        self.unmute(discord).await;
                    }
                    self.connected.store(discord.is_ready(), SeqCst);
                    let _ = done.send(());
                }
                () = discord.closed() => {}
            }
        }
    }

    async fn connect(&self, discord: &mut DiscordVoice, reconnect_at: &mut Option<Instant>) {
        if !self.wanted.load(SeqCst) || discord.is_ready() {
            return;
        }
        if let Err(error) = discord.connect().await {
            let details = json!({"error": format!("{error:#}")});
            if error.is::<AuthorizationRequired>() {
                self.log.warn("Waiting on Discord authorization", details);
            } else {
                self.log.info("Discord RPC not available yet", details);
            }
            reconnect_at.get_or_insert_with(|| Instant::now() + RECONNECT_DELAY);
        }
    }

    async fn mute(&self, discord: &mut DiscordVoice) {
        if !discord.is_ready() || self.muted.load(SeqCst) {
            return;
        }
        if let Err(error) = self.try_mute(discord).await {
            self.muted.store(false, SeqCst);
            self.log.warn(
                "Could not mute Discord",
                json!({"error": format!("{error:#}")}),
            );
        }
    }

    async fn try_mute(&self, discord: &mut DiscordVoice) -> Result<()> {
        if !discord.is_in_voice_channel().await? {
            self.log.info(
                "Not in a Discord voice channel; leaving the microphone alone",
                Value::Null,
            );
        } else if discord.is_muted().await? {
            // The user's own mute stays, both now and when the dictation stops.
            self.log
                .info("Discord already muted; leaving it alone", Value::Null);
        } else {
            // Set first, so a stop while Discord answers still undoes the mute.
            self.muted.store(true, SeqCst);
            discord.set_mute(true).await?;
            self.log.info("Muted Discord for dictation", Value::Null);
        }
        Ok(())
    }

    async fn unmute(&self, discord: &mut DiscordVoice) {
        if self.muted.load(SeqCst) && discord.is_ready() {
            match discord.set_mute(false).await {
                Ok(()) => self
                    .log
                    .info("Unmuted Discord after dictation", Value::Null),
                Err(error) => self.log.warn(
                    "Could not unmute Discord",
                    json!({"error": format!("{error:#}")}),
                ),
            }
        }
        self.muted.store(false, SeqCst);
    }
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[async_trait]
impl DictationControl for DictationMute {
    fn status(&self) -> Value {
        json!({
            "available": self.config.enabled,
            "enabled": self.config.enabled && self.wanted.load(SeqCst),
            "connected": self.connected.load(SeqCst),
            "muted": self.muted.load(SeqCst),
        })
    }

    async fn set_enabled(&self, enabled: bool) -> Result<()> {
        self.wanted.store(enabled, SeqCst);
        write_atomic(
            &self.data_dir.join("dictation-mute-state.json"),
            format!("{}\n", json!({"enabled": enabled})),
        )?;
        self.log
            .info("Dictation mute toggled", json!({"enabled": enabled}));
        let (done, acted) = oneshot::channel();
        if let Some(running) = &*self.running.lock().unwrap() {
            let _ = running.toggled.send(done);
        } else {
            return Ok(());
        }
        let _ = acted.await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tokio::time::sleep;

    use super::*;
    use crate::{config::DiscordConfig, discord::fake::FakeDiscord};

    const START: &str = "[2026-08-13][10:29:38][handy_app_lib::actions][DEBUG] TranscribeAction::start called for binding: transcribe";
    const STOP: &str = "[2026-08-13][10:29:49][handy_app_lib::actions][DEBUG] TranscribeAction::stop called for binding: transcribe";
    const UNMUTE_DELAY: Duration = Duration::from_millis(300);

    #[test]
    fn parses_handy_log_lines() {
        assert_eq!(parse_line(START), Some(DictationEvent::Start));
        assert_eq!(parse_line(STOP), Some(DictationEvent::Stop));
        assert_eq!(
            parse_line(
                "[2026-08-13][10:29:49][handy_app_lib::utils][INFO] Initiating operation cancellation..."
            ),
            Some(DictationEvent::Stop)
        );
        for line in [
            "[2026-08-13][10:29:38][handy_app_lib::actions][DEBUG] TranscribeAction::start completed in 9.907ms",
            "[2026-08-13][10:29:49][handy_app_lib::actions][DEBUG] TranscribeAction::stop completed in 7.3931ms",
            "[2026-08-13][10:29:50][handy_app_lib::actions][DEBUG] Text pasted successfully in 223.6621ms",
        ] {
            assert_eq!(parse_line(line), None);
        }
    }

    #[test]
    fn follows_the_handy_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("handy.log");
        let mut log = HandyLog::new(path.clone());
        assert_eq!(log.read_events().unwrap(), []);

        std::fs::write(&path, format!("{START}\n")).unwrap();
        assert_eq!(
            log.read_events().unwrap(),
            [],
            "past dictations are ignored"
        );

        let mut file = File::options().append(true).open(&path).unwrap();
        write!(file, "{STOP}\r\nother\n{}", &START[..70]).unwrap();
        assert_eq!(log.read_events().unwrap(), [DictationEvent::Stop]);
        assert_eq!(log.read_events().unwrap(), []);
        writeln!(file, "{}", &START[70..]).unwrap();
        assert_eq!(log.read_events().unwrap(), [DictationEvent::Start]);

        std::fs::write(&path, format!("{STOP}\n")).unwrap();
        assert_eq!(
            log.read_events().unwrap(),
            [DictationEvent::Stop],
            "a truncated log is read from its start"
        );
    }

    struct Rig {
        fake: FakeDiscord,
        service: Arc<DictationMute>,
        log: File,
    }

    impl Rig {
        async fn start(in_voice: bool) -> Self {
            let fake = FakeDiscord::start(in_voice, Some("good")).await;
            let path = fake.dir.path().join("handy.log");
            let log = File::create(&path).unwrap();
            let config = DictationMuteConfig {
                enabled: true,
                handy_log_path: path,
                poll_ms: 5,
                unmute_delay_ms: UNMUTE_DELAY.as_millis() as u64,
                discord: DiscordConfig {
                    client_id: "id".into(),
                    client_secret: "secret".into(),
                },
            };
            let service = DictationMute::new(config, fake.dir.path().into(), &Logger::stderr());
            service.start_with(fake.client());
            let rig = Self { fake, service, log };
            rig.until(|rig| rig.service.status()["connected"] == true)
                .await;
            rig
        }

        fn dictation(&mut self, line: &str) {
            writeln!(self.log, "{line}").unwrap();
        }

        async fn until(&self, done: impl Fn(&Self) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !done(self) {
                    sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("condition met in time");
        }

        async fn until_mutes(&self, expected: &[bool]) {
            self.until(|rig| rig.fake.mutes() == expected).await;
        }
    }

    #[tokio::test]
    async fn mutes_for_a_dictation_and_unmutes_after_the_chime_delay() {
        let mut rig = Rig::start(true).await;
        rig.dictation(START);
        rig.until_mutes(&[true]).await;
        assert_eq!(rig.service.status()["muted"], true);

        let stopped = Instant::now();
        rig.dictation(STOP);
        rig.until_mutes(&[true, false]).await;
        assert!(stopped.elapsed() >= UNMUTE_DELAY);
        rig.until(|rig| rig.service.status()["muted"] == false)
            .await;
        rig.service.stop().await;
        assert_eq!(rig.service.status()["connected"], false);
    }

    #[tokio::test]
    async fn keeps_the_mute_when_the_next_dictation_starts_inside_the_delay() {
        let mut rig = Rig::start(true).await;
        rig.dictation(START);
        rig.until_mutes(&[true]).await;
        rig.dictation(STOP);
        rig.dictation(START);
        sleep(UNMUTE_DELAY + Duration::from_millis(100)).await;
        assert_eq!(rig.fake.mutes(), [true], "no unmute and no second mute");
        rig.dictation(STOP);
        rig.until_mutes(&[true, false]).await;
        rig.service.stop().await;
    }

    #[tokio::test]
    async fn keeps_the_mute_when_no_stop_arrives() {
        let mut rig = Rig::start(true).await;
        rig.dictation(START);
        rig.until_mutes(&[true]).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(600)).await;
        tokio::time::resume();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(rig.fake.mutes(), [true]);
        assert_eq!(rig.service.status()["muted"], true);
        rig.service.stop().await;
    }

    #[tokio::test]
    async fn leaves_the_microphone_alone_outside_a_voice_channel_or_when_muted() {
        for in_voice in [false, true] {
            let mut rig = Rig::start(in_voice).await;
            rig.fake.account.lock().unwrap().muted = in_voice;
            rig.dictation(START);
            let last = if in_voice {
                "GET_VOICE_SETTINGS"
            } else {
                "GET_SELECTED_VOICE_CHANNEL"
            };
            rig.until(|rig| rig.fake.calls().iter().any(|call| call == last))
                .await;
            rig.dictation(STOP);
            sleep(UNMUTE_DELAY + Duration::from_millis(100)).await;
            assert!(rig.fake.mutes().is_empty());
            rig.service.stop().await;
        }
    }

    #[tokio::test]
    async fn unmutes_when_the_service_stops_mid_dictation() {
        let mut rig = Rig::start(true).await;
        rig.dictation(START);
        rig.until_mutes(&[true]).await;
        rig.service.stop().await;
        assert_eq!(rig.fake.mutes(), [true, false]);
    }

    #[tokio::test]
    async fn the_toggle_unmutes_and_survives_a_restart() {
        let mut rig = Rig::start(true).await;
        rig.dictation(START);
        rig.until_mutes(&[true]).await;
        rig.service.set_enabled(false).await.unwrap();
        assert_eq!(rig.fake.mutes(), [true, false]);
        let status = rig.service.status();
        assert_eq!(
            (&status["enabled"], &status["muted"]),
            (&json!(false), &json!(false))
        );

        rig.dictation(START);
        sleep(Duration::from_millis(50)).await;
        assert_eq!(rig.fake.mutes(), [true, false], "no mute while turned off");
        rig.service.stop().await;

        let data_dir = rig.fake.dir.path().to_owned();
        let restarted = DictationMute::new(rig.service.config.clone(), data_dir, &Logger::stderr());
        assert_eq!(restarted.status()["enabled"], false);
        restarted.set_enabled(true).await.unwrap();
        assert_eq!(restarted.status()["enabled"], true);
    }
}
