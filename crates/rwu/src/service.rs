//! Starts every part of the service and stops them again in reverse.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    audio::{channels::ChannelVolumeService, modes::AudioModeService},
    clipboard::ClipboardService,
    config::AppConfig,
    control_server::{self, ControlDeps, ControlServer},
    dictation::DictationMute,
    doorbell::DoorbellOverlay,
    install::{OVERLAY_EXE, TRAY_EXE},
    instance,
    logger::Logger,
    matrix::SlotRecovery,
    mqtt::MqttSync,
    panel_context::PanelContextServer,
    qwen_guard::QwenGuard,
    tray::TraySupervisor,
    types::{Notifier, ProcessControl, WindowsAudio},
    updater::{self, Updater},
    vr_recovery::{SystemVrDeps, VrRecoveryService},
    wallpaper::WallpaperService,
    win::{audio::AudioSystem, processes::Processes, toast::Toaster},
};

/// What reaches outside the service. Tests replace it.
pub struct System {
    pub audio: Arc<dyn WindowsAudio>,
    pub processes: Arc<dyn ProcessControl>,
    pub notifier: Arc<dyn Notifier>,
    pub tray_exe: PathBuf,
    pub overlay_exe: PathBuf,
}

impl System {
    pub fn real(config: &AppConfig, log: &Logger) -> Self {
        let service_exe = std::env::current_exe().unwrap_or_default();
        Self {
            audio: AudioSystem::new(
                Duration::from_millis(config.audio.endpoint_resync_ms),
                config.audio.locked_default_devices.clone(),
                log.child("audio"),
            ),
            processes: Arc::new(Processes),
            notifier: Arc::new(Toaster::new(config.notifications.clone(), log)),
            tray_exe: service_exe.with_file_name(TRAY_EXE),
            overlay_exe: service_exe.with_file_name(OVERLAY_EXE),
        }
    }
}

pub struct Service {
    log: Logger,
    qwen: JoinHandle<()>,
    updater: Arc<Updater>,
    windows: Arc<dyn WindowsAudio>,
    channels: Arc<ChannelVolumeService>,
    slots: SlotRecovery,
    control: Option<ControlServer>,
    mqtt: MqttSync,
    tray: TraySupervisor,
    doorbell: DoorbellOverlay,
    clipboard: Option<ClipboardService>,
    dictation: Arc<DictationMute>,
    panel: Option<PanelContextServer>,
}

impl Service {
    /// `quit` is cancelled when the service should stop: the user chose Exit, or an update waits.
    pub async fn start(
        config: AppConfig,
        data_dir: PathBuf,
        system: System,
        quit: CancellationToken,
        log: &Logger,
    ) -> Result<Self> {
        let System {
            audio: windows,
            processes,
            notifier,
            tray_exe,
            overlay_exe,
        } = system;
        updater::notify_completed(&config.updater, &*notifier, log);

        let runtime_dir = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
            .join("qwen4-local\\bin\\llama.cpp");
        let qwen_guard = QwenGuard::new(processes.clone(), runtime_dir, log);
        let qwen = qwen_guard.start();

        let restart = quit.clone();
        let updater = Updater::new(
            config.updater.clone(),
            config.notifications.app_name.clone(),
            &data_dir,
            notifier,
            Arc::new(move || restart.cancel()),
            log,
        );
        updater.start();

        let channels = ChannelVolumeService::new(&config, windows.clone(), log);
        channels.start()?;
        let modes = AudioModeService::new(
            &config,
            channels.clone(),
            windows.clone(),
            data_dir.clone(),
            log,
        );
        let slots = SlotRecovery::start(&config, modes.clone(), channels.clone(), log);

        // The journal must be read before MQTT connects, because Home Assistant acts on the
        // first status it gets.
        let deps = Arc::new(SystemVrDeps::new(
            &config,
            data_dir.clone(),
            processes.clone(),
        ));
        let vr = VrRecoveryService::new(&config, deps, log);
        vr.start().await;

        let dictation = DictationMute::new(config.dictation_mute.clone(), data_dir.clone(), log);
        let (visits, visitors) = mpsc::unbounded_channel();
        let mqtt = MqttSync::start(
            config.mqtt.clone(),
            data_dir.clone(),
            modes.clone(),
            modes.events(),
            channels.clone(),
            vr,
            visits,
            log,
        );
        let doorbell = DoorbellOverlay::start(
            overlay_exe,
            config.doorbell,
            data_dir.join("overlay"),
            processes,
            visitors,
            log,
        );
        let control = if config.control.enabled {
            let deps = ControlDeps {
                config: config.control.clone(),
                data_dir: data_dir.clone(),
                modes,
                channels: channels.clone(),
                dictation: dictation.clone(),
                qwen: qwen_guard,
                updater: updater.clone(),
                wallpapers: Arc::new(WallpaperService::new(data_dir.clone(), log)),
                log: log.clone(),
            };
            Some(control_server::start(deps).await?)
        } else {
            None
        };
        dictation.start();

        let clipboard = optional(
            log,
            "clipboard",
            ClipboardService::start(config.clipboard, log),
        );
        let panel = PanelContextServer::start(config.panel_context, log).await;
        let panel = optional(log, "panel-context", panel);
        let on_quit = {
            let (data_dir, log) = (data_dir, log.clone());
            move || {
                if let Err(error) = instance::record_manual_exit(&data_dir) {
                    log.error(
                        "Could not record the exit",
                        json!({"error": error.to_string()}),
                    );
                }
                quit.cancel();
            }
        };
        let tray = TraySupervisor::start(tray_exe, config.control, Arc::new(on_quit), log);
        log.info("Service started", Value::Null);
        Ok(Self {
            log: log.clone(),
            qwen,
            updater,
            windows,
            channels,
            slots,
            control,
            mqtt,
            tray,
            doorbell,
            clipboard,
            dictation,
            panel,
        })
    }

    pub fn control_addr(&self) -> Option<std::net::SocketAddr> {
        self.control.as_ref().map(ControlServer::addr)
    }

    pub async fn stop(self) {
        self.log.info("Service stopping", Value::Null);
        drop((
            self.tray,
            self.doorbell,
            self.panel,
            self.clipboard,
            self.slots,
        ));
        self.dictation.stop().await;
        if let Some(control) = self.control {
            control.stop().await;
        }
        self.mqtt.stop().await;
        self.channels.stop();
        self.windows.stop();
        self.updater.stop();
        self.qwen.abort();
        self.log.info("Service stopped", Value::Null);
    }
}

/// A side feature that cannot start must not take audio control down with it.
fn optional<T>(log: &Logger, name: &str, result: Result<T>) -> Option<T> {
    result
        .inspect_err(|error| {
            log.error(
                "Module failed to start",
                json!({"module": name, "error": format!("{error:#}")}),
            );
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::Path, time::Duration};

    use async_trait::async_trait;
    use tokio::net::UdpSocket;

    use super::*;
    use crate::{
        audio::{
            channels::tests::endpoint,
            modes::tests::{DESKTOP, FakeMatrix, Setup},
        },
        config::AudioChannelConfig,
        matrix::MatrixLink,
        mqtt::tests::{Observer, TestBroker, until},
        types::{AudioEvent, PolicyMode},
    };

    struct NoProcesses;

    #[async_trait]
    impl ProcessControl for NoProcesses {
        fn running(&self, _: &[&str]) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn ids_under(&self, _: &Path) -> Result<Vec<u32>> {
            Ok(Vec::new())
        }
        fn kill(&self, id: u32) -> Result<()> {
            panic!("killed {id}")
        }
        async fn stop(&self, names: &[&str]) -> Result<()> {
            panic!("stopped {names:?}")
        }
    }

    impl Notifier for NoProcesses {
        fn send(&self, _: &str, _: &str) {}
    }

    /// Puts the fake Matrix behind the real VBAN protocol.
    async fn serve(matrix: Arc<FakeMatrix>) -> u16 {
        const HEADER_BYTES: usize = 28;
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buffer = vec![0; 65_536];
            loop {
                // Windows reports a sender that already closed its socket as an error.
                let Ok((length, sender)) = socket.recv_from(&mut buffer).await else {
                    continue;
                };
                let command = std::str::from_utf8(&buffer[HEADER_BYTES..length]).unwrap();
                if command.contains("= ?") {
                    let reply = matrix.request(command, Duration::ZERO).await.unwrap();
                    let packet = [&buffer[..HEADER_BYTES], reply.as_bytes()].concat();
                    socket.send_to(&packet, sender).await.unwrap();
                } else {
                    matrix.send(command).await.unwrap();
                }
            }
        });
        port
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_from_home_assistant_to_matrix_and_back() {
        let setup = Setup::new();
        let data = tempfile::tempdir().unwrap();
        let broker = TestBroker::start().await;
        let home_assistant = Observer::connect(&broker, "home-assistant").await;

        let mut config = setup.config.clone();
        config.mqtt = crate::mqtt::tests::config(broker.broker.port());
        config.matrix.host = "127.0.0.1".into();
        config.matrix.port = serve(setup.matrix.clone()).await;
        config.audio.channels = vec![AudioChannelConfig {
            name: "Music".into(),
            endpoint_name_contains: "Music Audio".into(),
            preset_patch: 4,
        }];
        config.control.enabled = true;
        config.control.port = 0;
        config.updater.enabled = false;
        config.clipboard.enabled = false;
        config.panel_context.enabled = false;
        config.dictation_mute.enabled = false;

        // The user chooses Exit at once.
        let tray_exe = data.path().join("tray.cmd");
        std::fs::write(&tray_exe, "@exit 42").unwrap();
        let system = System {
            audio: setup.windows.clone(),
            processes: Arc::new(NoProcesses),
            notifier: Arc::new(NoProcesses),
            tray_exe,
            overlay_exe: PathBuf::new(),
        };
        let quit = CancellationToken::new();
        let service = Service::start(
            config,
            data.path().into(),
            system,
            quit.clone(),
            &Logger::stderr(),
        )
        .await
        .unwrap();
        let api = format!("http://{}", service.control_addr().unwrap());
        let get = async |path: &str| -> Value {
            let reply = reqwest::get(format!("{api}{path}")).await.unwrap();
            reply.error_for_status().unwrap().json().await.unwrap()
        };

        let mut music = endpoint("Music Audio (VB-Audio Matrix VAIO)", 0.5);
        setup
            .windows
            .emit(AudioEvent::Snapshot(vec![music.clone()]));
        until("availability", || {
            home_assistant.payloads("availability") == ["online"]
        })
        .await;

        home_assistant.send("audio/mode/set", "tws", false).await;
        until("the mode", || {
            home_assistant.payloads("audio/mode/state") == ["tws"]
        })
        .await;
        {
            let matrix = setup.matrix.state.lock().unwrap();
            assert_eq!(matrix.device, "Nothing Ear");
            assert!(matrix.routed.contains(DESKTOP));
        }
        let modes = get("/audio/modes").await;
        assert!(modes.to_string().contains("Nothing Ear"), "{modes}");

        let reply = reqwest::Client::new()
            .post(format!("{api}/audio/volumes/Music"))
            .json(&json!({"volumePercent": 30}))
            .send()
            .await
            .unwrap();
        assert!(
            reply.status().is_success(),
            "{}",
            reply.text().await.unwrap()
        );
        assert!(
            setup
                .windows
                .batches
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|policy| policy.mode == PolicyMode::Set && policy.volume_percent == 30)
        );

        music.volume_scalar = 0.3;
        music.volume_percent = 30;
        setup.windows.emit(AudioEvent::Endpoint(music));
        until("the volume", || {
            home_assistant
                .payloads("audio/volume/music/state")
                .last()
                .is_some_and(|volume| volume == "30")
        })
        .await;
        let volumes = get("/audio/volumes").await;
        assert!(volumes.to_string().contains("30"), "{volumes}");

        tokio::time::timeout(Duration::from_secs(10), quit.cancelled())
            .await
            .unwrap();
        assert!(instance::should_stay_exited(data.path(), false));
        tokio::time::timeout(Duration::from_secs(10), service.stop())
            .await
            .unwrap();
    }
}
