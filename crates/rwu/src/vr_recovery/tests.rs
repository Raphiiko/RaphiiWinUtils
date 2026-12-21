use std::sync::atomic::AtomicU32;

use super::*;

const INSTANCE: &str = "wrld_12345678-1234-1234-1234-123456789abc:42~region(eu)";
const STOP_STACK: &str =
    "stop:VRChat,OyasumiVR,vrstartup,vrmonitor,vrserver,vrcompositor,vrdashboard";

type SaveCheck = Box<dyn Fn(&VrStatus) -> bool + Send + Sync>;

/// A PC on which the whole VR stack runs. Launches and stops work at once unless a field says
/// otherwise.
struct Fake {
    started: Instant,
    /// What happened, with the seconds since the start.
    events: Mutex<Vec<(u64, String)>>,
    running: Mutex<BTreeSet<String>>,
    saved: Mutex<Vec<VrStatus>>,
    journal: Option<VrStatus>,
    joined: bool,
    stop_hangs: AtomicBool,
    /// Processes that a supervisor starts again right after they are stopped.
    restarting: Vec<&'static str>,
    /// Launches of this app id do nothing this many times.
    ignored_launches: (&'static str, AtomicU32),
    save_fails: SaveCheck,
    save_hangs: SaveCheck,
    release_saves: tokio::sync::Notify,
}

impl Default for Fake {
    fn default() -> Self {
        let running = [
            "steam",
            "steamwebhelper",
            "vrmonitor",
            "vrserver",
            "oyasumivr",
            "vrchat",
        ];
        Self {
            started: Instant::now(),
            events: Mutex::default(),
            running: Mutex::new(running.map(Into::into).into()),
            saved: Mutex::default(),
            journal: None,
            joined: true,
            stop_hangs: AtomicBool::new(false),
            restarting: Vec::new(),
            ignored_launches: ("", AtomicU32::new(0)),
            save_fails: Box::new(|_| false),
            save_hangs: Box::new(|_| false),
            release_saves: tokio::sync::Notify::new(),
        }
    }
}

impl Fake {
    fn event(&self, event: impl Into<String>) {
        let at = self.started.elapsed().as_secs();
        self.events.lock().unwrap().push((at, event.into()));
    }

    fn events(&self) -> Vec<String> {
        let events = self.events.lock().unwrap();
        events.iter().map(|(_, event)| event.clone()).collect()
    }

    fn position(&self, event: &str) -> usize {
        let found = self.events().iter().position(|e| e == event);
        found.unwrap_or_else(|| panic!("no {event} in {:?}", self.events()))
    }

    fn count(&self, prefix: &str) -> usize {
        self.events()
            .iter()
            .filter(|e| e.starts_with(prefix))
            .count()
    }

    fn last_saved(&self) -> VrStatus {
        self.saved.lock().unwrap().last().unwrap().clone()
    }

    fn add_running(&self, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string());
        self.running.lock().unwrap().extend(names);
    }
}

#[async_trait]
impl VrDeps for Fake {
    async fn find_last_instance(&self) -> Result<Option<String>> {
        self.event("find-instance");
        Ok(Some(INSTANCE.into()))
    }
    async fn has_joined_since(&self, instance_id: &str, _since: SystemTime) -> Result<bool> {
        Ok(self.joined && instance_id == INSTANCE)
    }
    async fn running(&self, names: &[&str]) -> Result<BTreeSet<String>> {
        self.event(format!("probe:{}", names.join(",")));
        let running = self.running.lock().unwrap();
        let names = names.iter().map(|name| name.to_lowercase());
        Ok(names.filter(|name| running.contains(name)).collect())
    }
    async fn stop(&self, names: &[&str]) -> Result<()> {
        self.event(format!("stop:{}", names.join(",")));
        if self.stop_hangs.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        for name in names {
            self.running.lock().unwrap().remove(&name.to_lowercase());
        }
        self.add_running(&self.restarting);
        Ok(())
    }
    async fn launch_steam_client(&self) -> Result<()> {
        self.event("launch-steam");
        self.add_running(&["steam", "steamwebhelper"]);
        Ok(())
    }
    async fn launch_steam_app(&self, app_id: &str, args: &[String]) -> Result<()> {
        self.event(format!(
            "launch:{}",
            [&[app_id.into()], args].concat().join(":")
        ));
        let (ignored, left) = &self.ignored_launches;
        if app_id == *ignored && left.load(Ordering::Relaxed) > 0 {
            left.fetch_sub(1, Ordering::Relaxed);
            return Ok(());
        }
        self.add_running(match app_id {
            "250820" => &["vrmonitor", "vrserver"],
            "2538150" => &["oyasumivr"],
            "438100" => &["vrchat"],
            _ => panic!("unknown app {app_id}"),
        });
        Ok(())
    }
    async fn is_matrix_ready(&self) -> bool {
        self.event("matrix");
        true
    }
    async fn request_reboot(&self) -> Result<()> {
        self.event("reboot");
        Ok(())
    }
    async fn load_status(&self) -> Result<Option<VrStatus>> {
        Ok(self.journal.clone())
    }
    async fn save_status(&self, status: VrStatus) -> Result<()> {
        if (self.save_hangs)(&status) {
            self.release_saves.notified().await;
        }
        if (self.save_fails)(&status) {
            bail!("disk full");
        }
        self.saved.lock().unwrap().push(status);
        Ok(())
    }
    async fn boot_marker(&self) -> Result<String> {
        Ok("boot-2".into())
    }
}

fn config() -> AppConfig {
    let mut config = AppConfig::default();
    config.vr_stack_startup.max_launch_attempts = 1;
    config
}

fn service(fake: Fake) -> (Arc<VrRecoveryService>, Arc<Fake>) {
    service_with(config(), fake)
}

fn service_with(config: AppConfig, fake: Fake) -> (Arc<VrRecoveryService>, Arc<Fake>) {
    let fake = Arc::new(fake);
    let service = VrRecoveryService::new(&config, fake.clone(), &Logger::stderr());
    (service, fake)
}

fn journal(action: VrAction, phase: VrPhase) -> Option<VrStatus> {
    Some(VrStatus {
        operation_id: Some("saved-1".into()),
        action: Some(action),
        phase,
        instance_id: Some(INSTANCE.into()),
        boot_marker: Some("boot-1".into()),
        ..Default::default()
    })
}

fn no_flush() -> BeforeReboot {
    Box::new(|| Box::pin(async { Ok(()) }))
}

async fn until(service: &VrRecoveryService, phase: VrPhase) {
    for _ in 0..1_000_000 {
        if service.status().phase == phase {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("still {:?}, not {phase:?}", service.status());
}

/// Starts a recovery in the background and lets it run into `phase`.
async fn start_until(
    service: &Arc<VrRecoveryService>,
    id: &str,
    phase: VrPhase,
) -> JoinHandle<VrRequestResult> {
    let (background, id) = (service.clone(), id.to_owned());
    let task = tokio::spawn(async move { background.start_vrchat(Some(id)).await });
    until(service, phase).await;
    task
}

fn completed(service: &VrRecoveryService) -> Vec<VrPhase> {
    service.status().completed_phases.unwrap()
}

#[tokio::test(start_paused = true)]
async fn soft_recovery_restarts_the_stack_in_order_and_rejoins() {
    let (service, fake) = service(Fake::default());
    let mut changes = service.subscribe();
    let result = service.recover_last_instance(None).await;
    assert!(result.accepted);
    assert_eq!(result.operation_id, service.status().operation_id);

    let rejoin = format!("launch:438100:vrchat://launch?ref=vrchat.com&id={INSTANCE}");
    let stop = format!("{STOP_STACK},steam,steamwebhelper");
    let events = fake.events.lock().unwrap().clone();
    // SteamVR exits within 5 s of the stop, and Steam settles 5 s after its start.
    let serial = [
        (0, "find-instance"),
        (0, &stop),
        (5, "probe:steam"),
        (5, "launch-steam"),
        (5, "probe:steam,steamwebhelper"),
        (10, "probe:vrmonitor,vrserver"),
        (10, "launch:250820"),
        (10, "probe:vrmonitor,vrserver"),
    ];
    assert_eq!(events[..8], serial.map(|(at, event)| (at, event.into())));
    let mut parallel: Vec<_> = events[8..]
        .iter()
        .map(|(_, event)| event.as_str())
        .collect();
    parallel.sort();
    assert_eq!(
        parallel,
        [
            "launch:2538150",
            &rejoin,
            "probe:oyasumivr",
            "probe:oyasumivr",
            "probe:vrchat",
        ]
    );

    let mut phases = Vec::new();
    while let Ok(status) = changes.try_recv() {
        phases.push(status.phase);
    }
    assert!(phases.contains(&VrPhase::StoppingVrStack));
    let status = service.status();
    assert_eq!(status.phase, VrPhase::Completed);
    assert_eq!(status.active_phases, Some(vec![]));
    assert_eq!(status.instance_id.as_deref(), Some(INSTANCE));
    let completed = completed(&service);
    assert_eq!(
        completed[..4],
        [
            VrPhase::SoftRecovering,
            VrPhase::StoppingVrStack,
            VrPhase::WaitingForSteam,
            VrPhase::WaitingForSteamVr,
        ]
    );
    for phase in [
        VrPhase::LaunchingVrChat,
        VrPhase::WaitingForOyasumi,
        VrPhase::VerifyingRejoin,
    ] {
        assert!(completed[4..].contains(&phase));
    }
    assert_eq!(fake.last_saved(), status);
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_rejoin_completes_with_a_warning() {
    let (service, _) = service(Fake {
        joined: false,
        ..Default::default()
    });
    assert!(service.recover_last_instance(None).await.accepted);
    let status = service.status();
    assert_eq!(status.phase, VrPhase::CompletedWithWarning);
    assert!(status.reason.unwrap().contains("not confirmed"));
}

#[tokio::test(start_paused = true)]
async fn start_does_not_relaunch_a_steamvr_that_restarted_by_itself() {
    let (service, fake) = service(Fake {
        restarting: vec!["vrmonitor", "vrserver"],
        ..Default::default()
    });
    assert!(service.start_vrchat(None).await.accepted);
    assert_eq!(fake.count("launch:250820"), 0);
    assert_eq!(fake.count(STOP_STACK), 1);
    assert_eq!(fake.count(&format!("{STOP_STACK},steam")), 0);
    assert_eq!(service.status().phase, VrPhase::Completed);
}

#[tokio::test(start_paused = true)]
async fn a_new_recovery_replaces_one_that_is_stuck() {
    let (service, fake) = service(Fake {
        stop_hangs: AtomicBool::new(true),
        ..Default::default()
    });
    let stuck = start_until(&service, "panel-1", VrPhase::StoppingVrStack).await;
    fake.stop_hangs.store(false, Ordering::Relaxed);
    let result = service.recover_last_instance(Some("panel-2".into())).await;
    assert_eq!(result, accepted("panel-2"));
    let stuck = stuck.await.unwrap();
    assert!(!stuck.accepted);
    assert_eq!(
        stuck.reason.as_deref(),
        Some("recovery was superseded or cancelled")
    );
    assert_eq!(service.status().operation_id.as_deref(), Some("panel-2"));
    assert_eq!(service.status().phase, VrPhase::Completed);
}

#[tokio::test(start_paused = true)]
async fn a_prepared_recovery_replaces_one_that_is_stuck() {
    let (service, _) = service(Fake {
        stop_hangs: AtomicBool::new(true),
        ..Default::default()
    });
    let stuck = start_until(&service, "panel-1", VrPhase::StoppingVrStack).await;
    let prepared = service.prepare(VrAction::SoftRecover, "panel-2").await;
    assert!(prepared.accepted);
    assert!(!stuck.await.unwrap().accepted);
    let status = service.status();
    assert_eq!(status.operation_id.as_deref(), Some("panel-2"));
    assert_eq!(status.phase, VrPhase::SoftRecovering);
    assert_eq!(status.active_phases, Some(vec![VrPhase::SoftRecovering]));
}

#[tokio::test(start_paused = true)]
async fn a_local_recovery_interrupted_by_a_restart_is_reported_as_failed() {
    let (service, fake) = service(Fake {
        journal: journal(VrAction::SoftRecover, VrPhase::StoppingVrStack),
        ..Default::default()
    });
    service.start().await;
    let status = service.status();
    assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
    assert_eq!(
        status.reason.as_deref(),
        Some("RaphiiWinUtils restarted during soft-recover at stopping-vr-stack")
    );
    assert_eq!(fake.last_saved(), status);
    assert!(service.start_vrchat(Some("panel-2".into())).await.accepted);
}

#[tokio::test(start_paused = true)]
async fn merges_correlated_home_assistant_steps_into_the_history() {
    let (service, fake) = service(Fake::default());
    let prepared = service.prepare(VrAction::SoftRecover, "panel-1").await;
    assert_eq!(prepared, accepted("panel-1"));
    assert!(fake.events().is_empty());
    let audio = VrPhase::SettingAudioMode;
    let stale = service.report_external_phase("stale", audio, false).await;
    assert!(!stale.accepted);

    service.report_external_phase("panel-1", audio, false).await;
    assert_eq!(service.status().active_phases, Some(vec![audio]));
    service.report_external_phase("panel-1", audio, true).await;
    let late = service.report_external_phase("panel-1", audio, false).await;
    assert!(late.accepted);
    assert_eq!(service.status().active_phases, Some(vec![]));

    let lighthouses = VrPhase::TurningLighthousesOff;
    for completed in [false, true] {
        service
            .report_external_phase("panel-1", lighthouses, completed)
            .await;
    }
    let run = service.recover_last_instance(Some("panel-1".into())).await;
    assert!(run.accepted);
    assert_eq!(
        completed(&service)[..3],
        [VrPhase::SoftRecovering, audio, lighthouses]
    );
}

#[tokio::test(start_paused = true)]
async fn a_prepared_recovery_survives_a_restart_and_requires_the_same_action() {
    let (first, fake) = service(Fake::default());
    first.prepare(VrAction::Start, "panel-1").await;
    let other = first.prepare(VrAction::SoftRecover, "panel-1").await;
    assert!(!other.accepted);
    let saved = fake.last_saved();
    assert_eq!(saved.prepared, Some(true));

    let (second, fake) = service(Fake {
        journal: Some(saved),
        ..Default::default()
    });
    second.start().await;
    let other = second.recover_last_instance(Some("panel-1".into())).await;
    assert!(!other.accepted);
    assert!(second.start_vrchat(Some("panel-1".into())).await.accepted);
    assert_eq!(fake.count("launch:438100"), 1);
    assert_eq!(second.status().prepared, Some(false));
}

#[tokio::test(start_paused = true)]
async fn does_not_reserve_a_disabled_recovery() {
    let mut config = config();
    config.vr_chat_recovery.enabled = false;
    config.hard_recovery.enabled = false;
    let (service, _) = service_with(config, Fake::default());
    for action in [VrAction::Start, VrAction::HardRecover] {
        assert!(!service.prepare(action, "panel-1").await.accepted);
    }
    assert!(!service.start_vrchat(None).await.accepted);
    assert!(!service.hard_recover("1".into(), no_flush()).await.accepted);
    assert_eq!(service.status().phase, VrPhase::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_repeated_command_runs_once() {
    let (service, fake) = service(Fake {
        save_hangs: Box::new(|status| {
            status.prepared == Some(false) && status.completed_phases == Some(vec![])
        }),
        ..Default::default()
    });
    service.prepare(VrAction::Start, "panel-1").await;
    let first = start_until(&service, "panel-1", VrPhase::Starting).await;
    // The prepared status already shows this phase, so let the command itself arrive.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(service.status().prepared, Some(false));
    let duplicate = service.start_vrchat(Some("panel-1".into())).await;
    assert_eq!(duplicate, accepted("panel-1"));
    let other = service.recover_last_instance(Some("panel-1".into())).await;
    assert!(!other.accepted);
    fake.release_saves.notify_one();
    assert!(first.await.unwrap().accepted);
    // Nor does it run again after the end.
    assert!(service.start_vrchat(Some("panel-1".into())).await.accepted);
    assert_eq!(fake.count("launch:438100"), 1);
}

#[tokio::test(start_paused = true)]
async fn vrchat_and_oyasumi_start_together_once_steamvr_is_ready() {
    let (service, fake) = service(Fake::default());
    let mut changes = service.subscribe();
    assert!(service.start_vrchat(None).await.accepted);
    let steam_vr = fake.position("launch:250820");
    let ready = steam_vr + 1;
    assert_eq!(fake.events()[ready], "probe:vrmonitor,vrserver");
    assert!(fake.position("launch:2538150") > ready);
    assert!(fake.position("launch:438100") > ready);
    let mut parallel = false;
    while let Ok(status) = changes.try_recv() {
        let active = status.active_phases.unwrap();
        parallel |= active.contains(&VrPhase::WaitingForOyasumi)
            && active.contains(&VrPhase::LaunchingVrChat);
    }
    assert!(parallel);
}

#[tokio::test(start_paused = true)]
async fn vrchat_starts_even_when_oyasumi_never_becomes_ready() {
    let (service, fake) = service(Fake {
        ignored_launches: ("2538150", AtomicU32::new(9)),
        ..Default::default()
    });
    let result = service.start_vrchat(None).await;
    assert!(!result.accepted);
    assert!(result.reason.unwrap().contains("OyasumiVR did not become"));
    assert_eq!(fake.count("launch:2538150"), 1);
    assert_eq!(fake.count("launch:438100"), 1);
    let completed = completed(&service);
    assert!(completed.contains(&VrPhase::LaunchingVrChat));
    assert!(!completed.contains(&VrPhase::WaitingForOyasumi));
    assert_eq!(service.status().phase, VrPhase::FailedNeedsAttention);
}

#[tokio::test(start_paused = true)]
async fn start_retries_when_steam_drops_the_first_vrchat_launch() {
    let mut config = config();
    config.vr_stack_startup.max_launch_attempts = 2;
    let fake = Fake {
        ignored_launches: ("438100", AtomicU32::new(1)),
        ..Default::default()
    };
    let (service, fake) = service_with(config, fake);
    assert!(service.start_vrchat(None).await.accepted);
    assert_eq!(fake.count("launch:438100"), 2);
    assert_eq!(fake.count("stop:vrchat"), 1);
    assert_eq!(service.status().phase, VrPhase::Completed);
    assert_eq!(service.status().attempt, Some(2));
}

#[tokio::test(start_paused = true)]
async fn a_local_recovery_replaces_a_stale_hard_recovery_journal() {
    let (service, fake) = service(Fake {
        journal: journal(VrAction::HardRecover, VrPhase::FailedNeedsAttention),
        ..Default::default()
    });
    service.start().await;
    assert!(service.recover_last_instance(None).await.accepted);
    let saved = fake.last_saved();
    assert_eq!(saved.action, Some(VrAction::SoftRecover));
    assert_eq!(saved.phase, VrPhase::Completed);
    assert_eq!((saved.reason, saved.boot_marker), (None, None));
}

#[tokio::test(start_paused = true)]
async fn nothing_replaces_a_hard_recovery_that_commanded_the_reboot() {
    let (service, fake) = service(Fake::default());
    let flushed = fake.clone();
    let before: BeforeReboot = Box::new(|| {
        Box::pin(async move {
            // The journal must be on disk before anything announces the reboot.
            assert_eq!(flushed.last_saved().phase, VrPhase::RebootCommanded);
            flushed.event("flush");
            Ok(())
        })
    });
    assert!(service.hard_recover("hard-1".into(), before).await.accepted);
    until(&service, VrPhase::RebootCommanded).await;
    tokio::time::sleep(Duration::from_millis(1)).await;

    for busy in [
        service.start_vrchat(None).await,
        service.prepare(VrAction::Start, "panel-1").await,
        service.hard_recover("hard-2".into(), no_flush()).await,
    ] {
        assert!(!busy.accepted);
        assert_eq!(
            busy.reason.as_deref(),
            Some("recovery is already active (reboot-commanded)")
        );
    }
    let saved = fake.last_saved();
    assert_eq!(saved.action, Some(VrAction::HardRecover));
    assert_eq!(saved.phase, VrPhase::RebootCommanded);
    assert_eq!(saved.boot_marker.as_deref(), Some("boot-2"));
    assert_eq!(saved.instance_id.as_deref(), Some(INSTANCE));
    assert_eq!(
        fake.events(),
        ["find-instance", STOP_STACK, "flush", "reboot"]
    );

    let cancelled = service.cancel(Some("hard-1"), None).await;
    assert_eq!(cancelled, accepted("hard-1"));
    assert_eq!(service.status().phase, VrPhase::Idle);
}

#[tokio::test(start_paused = true)]
async fn hard_recovery_does_not_reboot_without_its_journal() {
    let (service, fake) = service(Fake {
        save_fails: Box::new(|_| true),
        ..Default::default()
    });
    assert!(
        service
            .hard_recover("hard-1".into(), no_flush())
            .await
            .accepted
    );
    until(&service, VrPhase::FailedNeedsAttention).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    let reason = service.status().reason.unwrap();
    assert!(reason.contains("disk full"), "{reason}");
    assert!(fake.events().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_journal_failure_ends_the_parallel_startup() {
    let (service, fake) = service(Fake {
        save_fails: Box::new(|status| status.phase == VrPhase::LaunchingVrChat),
        ..Default::default()
    });
    assert!(!service.start_vrchat(None).await.accepted);
    tokio::time::sleep(Duration::from_secs(600)).await;
    let status = service.status();
    assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
    assert!(status.reason.as_ref().unwrap().contains("disk full"));
    assert_eq!(fake.count("launch:438100"), 0);
    assert_eq!(fake.last_saved(), status);
}

#[tokio::test(start_paused = true)]
async fn a_single_journal_failure_is_the_final_persisted_state() {
    let failed = AtomicBool::new(false);
    let (service, fake) = service(Fake {
        save_fails: Box::new(move |status| {
            status.phase == VrPhase::WaitingForOyasumi && !failed.swap(true, Ordering::Relaxed)
        }),
        ..Default::default()
    });
    assert!(!service.start_vrchat(None).await.accepted);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(fake.last_saved().phase, VrPhase::FailedNeedsAttention);
}

#[tokio::test(start_paused = true)]
async fn hard_recovery_resumes_after_the_reboot() {
    for phase in [VrPhase::RebootCommanded, VrPhase::AwaitingRwuAfterBoot] {
        let mut journal = journal(VrAction::HardRecover, phase);
        journal.as_mut().unwrap().completed_phases =
            Some(vec![VrPhase::Preparing, VrPhase::StoppingVrStack]);
        let (service, fake) = service(Fake {
            journal,
            running: Mutex::default(),
            ..Default::default()
        });
        service.start().await;
        assert_eq!(service.status().phase, VrPhase::AwaitingRwuAfterBoot);
        assert!(!service.resume_hard_recovery("other").await.accepted);
        assert!(service.resume_hard_recovery("saved-1").await.accepted);
        assert!(!service.resume_hard_recovery("saved-1").await.accepted);
        until(&service, VrPhase::Completed).await;

        let events = fake.events.lock().unwrap().clone();
        // The desktop settles for 90 s first.
        assert_eq!(events[0], (90, "matrix".into()));
        assert_eq!(events[1].1, "probe:steam");
        assert_eq!(fake.count("launch:438100:vrchat://"), 1);
        let completed = completed(&service);
        assert!(completed.contains(&VrPhase::AwaitingRwuAfterBoot));
        assert_eq!(
            completed.contains(&VrPhase::RebootCommanded),
            phase == VrPhase::RebootCommanded
        );
        assert!(!service.resume_hard_recovery("saved-1").await.accepted);
    }
}

#[tokio::test(start_paused = true)]
async fn a_restart_without_the_reboot_fails_the_hard_recovery() {
    let mut same_boot = journal(VrAction::HardRecover, VrPhase::RebootCommanded);
    same_boot.as_mut().unwrap().boot_marker = Some("boot-2".into());
    let stopping = journal(VrAction::HardRecover, VrPhase::StoppingVrStack);
    for (journal, reason) in [
        (same_boot, "without observing the requested Windows reboot"),
        (stopping, "during hard recovery at stopping-vr-stack"),
    ] {
        let (service, _) = service(Fake {
            journal,
            ..Default::default()
        });
        service.start().await;
        let status = service.status();
        assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
        assert!(status.reason.unwrap().contains(reason));
        assert!(!service.resume_hard_recovery("saved-1").await.accepted);
    }
}

#[tokio::test(start_paused = true)]
async fn the_watchdog_ends_a_stuck_recovery() {
    let (service, fake) = service(Fake {
        stop_hangs: AtomicBool::new(true),
        ..Default::default()
    });
    let started = Instant::now();
    assert!(!service.start_vrchat(Some("1".into())).await.accepted);
    assert_eq!(started.elapsed().as_secs(), 180);
    let status = service.status();
    assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
    assert_eq!(
        status.reason.as_deref(),
        Some("watchdog timeout at stopping-vr-stack")
    );
    assert_eq!(fake.last_saved(), status);
}

#[tokio::test(start_paused = true)]
async fn the_watchdog_leaves_a_finished_recovery_alone() {
    let (service, _) = service(Fake::default());
    assert!(service.start_vrchat(None).await.accepted);
    let status = service.status();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(service.status(), status);
}

#[tokio::test(start_paused = true)]
async fn cancel_stops_only_the_matching_recovery() {
    let (service, fake) = service(Fake {
        stop_hangs: AtomicBool::new(true),
        ..Default::default()
    });
    let stuck = start_until(&service, "panel-1", VrPhase::StoppingVrStack).await;
    assert!(!service.cancel(Some("other"), None).await.accepted);
    assert_eq!(service.status().phase, VrPhase::StoppingVrStack);
    let cancelled = service.cancel(Some("panel-1"), Some("lighthouse")).await;
    assert_eq!(cancelled, accepted("panel-1"));
    assert!(!stuck.await.unwrap().accepted);
    let status = service.status();
    assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
    assert_eq!(status.reason.as_deref(), Some("lighthouse"));
    assert_eq!(fake.last_saved(), status);
    assert_eq!(fake.count("launch"), 0);
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_journal_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hard-recovery-status.json"), "{").unwrap();
    let deps = SystemVrDeps::new(
        &config(),
        dir.path().into(),
        Arc::new(crate::win::processes::Processes),
    );
    let service = VrRecoveryService::new(&config(), Arc::new(deps), &Logger::stderr());
    service.start().await;
    let status = service.status();
    assert_eq!(status.phase, VrPhase::FailedNeedsAttention);
    assert!(
        status
            .reason
            .unwrap()
            .contains("Could not read hard recovery journal")
    );
}
