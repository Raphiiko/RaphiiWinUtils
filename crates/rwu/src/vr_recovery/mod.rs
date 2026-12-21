//! The one gate for every VR start and recovery path. Its status is journaled, so a reboot in a
//! hard recovery cannot leave the next instance of this service guessing.

mod system;

use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::json;
use tokio::{
    sync::{broadcast, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub use system::SystemVrDeps;

use crate::{
    config::AppConfig,
    logger::{Logger, now_iso},
    types::{BeforeReboot, VrAction, VrPhase, VrRecovery, VrRequestResult, VrStatus},
};

const JOURNAL_TIMEOUT: Duration = Duration::from_secs(10);

/// What a recovery needs from Windows, Steam, Matrix and VRChat. Process names compare
/// case-insensitively and come back lowercased.
#[async_trait]
pub trait VrDeps: Send + Sync {
    async fn find_last_instance(&self) -> Result<Option<String>>;
    async fn has_joined_since(&self, instance_id: &str, since: SystemTime) -> Result<bool>;
    async fn running(&self, names: &[&str]) -> Result<BTreeSet<String>>;
    async fn stop(&self, names: &[&str]) -> Result<()>;
    async fn launch_steam_client(&self) -> Result<()>;
    async fn launch_steam_app(&self, app_id: &str, args: &[String]) -> Result<()>;
    async fn is_matrix_ready(&self) -> bool;
    async fn request_reboot(&self) -> Result<()>;
    async fn load_status(&self) -> Result<Option<VrStatus>>;
    async fn save_status(&self, status: VrStatus) -> Result<()>;
    /// Stable within one Windows boot and different after a reboot.
    async fn boot_marker(&self) -> Result<String>;
}

#[derive(Debug, thiserror::Error)]
#[error("Recovery operation aborted")]
struct Aborted;

struct Operation {
    id: String,
    action: VrAction,
    aborted: CancellationToken,
    /// False while the operation is only prepared or waits for its resume after the reboot.
    running: AtomicBool,
}

struct State {
    status: VrStatus,
    active: Option<Arc<Operation>>,
    /// Phases that run now, oldest first.
    active_phases: Vec<VrPhase>,
    /// The last queued journal write; the next one waits for it, so writes keep their order.
    last_save: Option<JoinHandle<()>>,
}

impl State {
    fn is_active(&self, op: &Arc<Operation>) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, op))
    }

    fn is_operation(&self, id: &str) -> bool {
        self.active.as_ref().is_some_and(|op| op.id == id)
            || self.status.operation_id.as_deref() == Some(id)
    }

    /// Windows is already going down for a hard recovery, so nothing may replace it.
    fn is_reboot_pending(&self) -> bool {
        self.active.is_some() && self.status.phase == VrPhase::RebootCommanded
    }

    fn busy(&self) -> VrRequestResult {
        VrRequestResult {
            operation_id: self.status.operation_id.clone(),
            ..rejected(format!(
                "recovery is already active ({})",
                kebab(self.status.phase)
            ))
        }
    }

    fn abort_active(&mut self) -> Option<Arc<Operation>> {
        let op = self.active.take();
        if let Some(op) = &op {
            op.aborted.cancel();
        }
        op
    }

    fn start_phase(&mut self, phase: VrPhase) {
        if !self.active_phases.contains(&phase) {
            self.active_phases.push(phase);
        }
    }

    fn end_phase(&mut self, phase: VrPhase) {
        self.active_phases.retain(|&active| active != phase);
    }

    /// The status with the active phases as they are now; the newest one is the headline phase.
    fn with_active_phases(&self) -> VrStatus {
        VrStatus {
            phase: self
                .active_phases
                .last()
                .copied()
                .unwrap_or(self.status.phase),
            active_phases: Some(self.active_phases.clone()),
            ..self.status.clone()
        }
    }
}

/// Resolves when a journal write is done. `None` when there was nothing to write.
type Save = Option<oneshot::Receiver<Result<()>>>;

pub struct VrRecoveryService {
    config: AppConfig,
    deps: Arc<dyn VrDeps>,
    log: Logger,
    /// Never held across an await.
    state: Mutex<State>,
    changes: broadcast::Sender<VrStatus>,
    this: Weak<Self>,
}

impl VrRecoveryService {
    pub fn new(config: &AppConfig, deps: Arc<dyn VrDeps>, log: &Logger) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            config: config.clone(),
            deps,
            log: log.child("vr-recovery"),
            state: Mutex::new(State {
                status: VrStatus {
                    updated_at: "1970-01-01T00:00:00.000Z".into(),
                    ..Default::default()
                },
                active: None,
                active_phases: Vec::new(),
                last_save: None,
            }),
            changes: broadcast::channel(256).0,
            this: this.clone(),
        })
    }

    /// Loads the journal and picks up where the previous instance of this service stopped.
    pub async fn start(&self) {
        let saved = match self.deps.load_status().await {
            Ok(None) => return,
            Ok(Some(saved)) => saved,
            Err(error) => {
                let error = describe(&error);
                self.log
                    .error("Could not read recovery journal", json!({"error": error}));
                self.state().status = VrStatus {
                    phase: VrPhase::FailedNeedsAttention,
                    updated_at: now_iso(),
                    reason: Some(format!("Could not read hard recovery journal: {error}")),
                    ..Default::default()
                };
                return;
            }
        };
        let phase = saved.phase;
        let terminal = is_terminal(phase);
        let active_phases = saved
            .active_phases
            .clone()
            .unwrap_or_else(|| if terminal { Vec::new() } else { vec![phase] });
        self.state().status = VrStatus {
            active_phases: Some(active_phases.clone()),
            completed_phases: Some(saved.completed_phases.clone().unwrap_or_default()),
            ..saved.clone()
        };
        if terminal {
            return;
        }

        if let (Some(true), Some(id), Some(action)) =
            (saved.prepared, &saved.operation_id, saved.action)
        {
            {
                let mut state = self.state();
                self.begin(&mut state, id, action);
                state.active_phases = active_phases;
            }
            self.log.warn(
                "Prepared VR recovery is awaiting its correlated command",
                json!({"operationId": id, "action": action}),
            );
            return;
        }

        if saved.action != Some(VrAction::HardRecover) {
            let action = saved.action.map_or("recovery".into(), kebab);
            let reason = format!(
                "RaphiiWinUtils restarted during {action} at {}",
                kebab(phase)
            );
            return self.fail(None, reason).await;
        }
        match phase {
            VrPhase::AwaitingRwuAfterBoot => {}
            VrPhase::RebootCommanded => {
                let rebooted = match self.deps.boot_marker().await {
                    Ok(now) => saved.boot_marker.is_some_and(|before| before != now),
                    Err(error) => {
                        let reason =
                            format!("Could not check for the reboot: {}", describe(&error));
                        return self.fail(None, reason).await;
                    }
                };
                if !rebooted {
                    let reason =
                        "RaphiiWinUtils restarted without observing the requested Windows reboot";
                    return self.fail(None, reason.into()).await;
                }
                let change = self
                    .set_status(None, |state| {
                        let mut next = VrStatus {
                            active_phases: Some(vec![VrPhase::AwaitingRwuAfterBoot]),
                            ..at(VrPhase::AwaitingRwuAfterBoot, &state.status)
                        };
                        complete(&mut next, VrPhase::RebootCommanded);
                        next
                    })
                    .await;
                if change.is_err() {
                    return;
                }
            }
            _ => {
                let reason = format!(
                    "RaphiiWinUtils restarted during hard recovery at {}",
                    kebab(phase)
                );
                return self.fail(None, reason).await;
            }
        }
        if let Some(id) = &saved.operation_id {
            self.begin(&mut self.state(), id, VrAction::HardRecover);
        }
        self.log.warn(
            "Hard recovery is awaiting Home Assistant resume",
            json!({"operationId": saved.operation_id, "previousPhase": phase}),
        );
    }

    // ---- Operations ----

    fn is_enabled(&self, action: VrAction) -> bool {
        match action {
            VrAction::HardRecover => self.config.hard_recovery.enabled,
            VrAction::Start | VrAction::SoftRecover => self.config.vr_chat_recovery.enabled,
        }
    }

    /// Makes a new operation the active one and arms its watchdog. Aborts the one it replaces.
    fn begin(&self, state: &mut State, id: &str, action: VrAction) -> Arc<Operation> {
        if let Some(replaced) = state.abort_active() {
            self.log.warn(
                "Replacing the running VR recovery",
                json!({
                    "replacedOperationId": replaced.id,
                    "replacedAction": replaced.action,
                    "replacedPhase": state.status.phase,
                    "operationId": id,
                    "action": action
                }),
            );
        }
        state.active_phases.clear();
        let op = Arc::new(Operation {
            id: id.into(),
            action,
            aborted: CancellationToken::new(),
            running: AtomicBool::new(false),
        });
        state.active = Some(op.clone());

        let timeout = Duration::from_millis(match action {
            VrAction::Start => self.config.vr_chat_recovery.start_watchdog_timeout_ms,
            VrAction::SoftRecover => {
                self.config
                    .vr_chat_recovery
                    .soft_recovery_watchdog_timeout_ms
            }
            VrAction::HardRecover => self.config.hard_recovery.watchdog_timeout_ms,
        });
        let this = self.this.clone();
        let watched = op.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = watched.aborted.cancelled() => return,
                () = tokio::time::sleep(timeout) => {}
            }
            if let Some(this) = this.upgrade() {
                this.time_out(&watched);
            }
        });
        op
    }

    fn time_out(&self, op: &Arc<Operation>) {
        let mut state = self.state();
        if !state.is_active(op) || is_finished(&state, op) {
            return;
        }
        let reason = format!("watchdog timeout at {}", kebab(state.status.phase));
        let next = failed(&state.status, reason);
        self.change(&mut state, Some(op), next);
        state.abort_active();
    }

    /// Claims the operation for a command and records its first status, or answers the command
    /// when there is nothing to run: a repeated id is accepted once and never runs twice.
    fn claim(
        &self,
        action: VrAction,
        id: &str,
    ) -> std::result::Result<(Arc<Operation>, Save), VrRequestResult> {
        let mut state = self.state();
        let owned = state.active.clone().filter(|op| op.id == id);
        if let Some(op) = &owned {
            if op.action != action {
                return Err(rejected(
                    "operation ID belongs to a different recovery action",
                ));
            }
            if op.running.load(Ordering::Relaxed) {
                return Err(accepted(id));
            }
        } else if state.is_operation(id) {
            return Err(accepted(id));
        } else if state.is_reboot_pending() {
            return Err(state.busy());
        }

        let op = owned.unwrap_or_else(|| self.begin(&mut state, id, action));
        op.running.store(true, Ordering::Relaxed);
        let next = if state.status.operation_id.as_deref() == Some(id) {
            VrStatus {
                prepared: Some(false),
                ..state.status.clone()
            }
        } else {
            first_status(&mut state, &op, false)
        };
        let save = self.change(&mut state, Some(&op), next);
        Ok((op, save))
    }

    /// Runs a claimed operation on its own task, so it outlives the caller.
    fn spawn(
        &self,
        op: Arc<Operation>,
        task: impl Future<Output = Result<()>> + Send + 'static,
    ) -> JoinHandle<Result<()>> {
        let this = self.this();
        tokio::spawn(async move {
            let result = task.await;
            if let Err(error) = &result
                && !error.is::<Aborted>()
            {
                this.log.error(
                    "VR recovery stopped and needs attention",
                    json!({"operationId": op.id, "error": describe(error)}),
                );
            }
            let mut state = this.state();
            op.running.store(false, Ordering::Relaxed);
            if state.is_active(&op) && is_terminal(state.status.phase) {
                state.active = None;
            }
            result
        })
    }

    async fn run_local(&self, action: VrAction, id: Option<String>) -> VrRequestResult {
        if !self.is_enabled(action) {
            return rejected("VR recovery is disabled");
        }
        let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (op, save) = match self.claim(action, &id) {
            Ok(claimed) => claimed,
            Err(answer) => return answer,
        };
        let this = self.this();
        let running = op.clone();
        let task = self.spawn(op.clone(), async move {
            let result = this.recover_locally(&running, save).await;
            this.report_failure(&running, result).await
        });
        let reason = match task.await {
            Ok(Ok(())) if !op.aborted.is_cancelled() => return accepted(&id),
            Ok(Err(error)) if !error.is::<Aborted>() => describe(&error),
            Err(error) => describe(&error.into()),
            _ => "recovery was superseded or cancelled".into(),
        };
        VrRequestResult {
            operation_id: Some(id),
            ..rejected(reason)
        }
    }

    async fn recover_locally(&self, op: &Arc<Operation>, first: Save) -> Result<()> {
        self.saved(Some(op), first, false).await?;
        let instance_id = if op.action == VrAction::SoftRecover {
            self.capture_last_instance(op).await?
        } else {
            None
        };
        self.complete_phase(op, initial_phase(op.action)).await?;
        self.stop_vr_stack(op).await?;
        let rejoined = self.start_vr_stack(op, instance_id.as_deref()).await?;
        self.finish(op, rejoined).await
    }

    async fn prepare_reboot(
        &self,
        op: &Arc<Operation>,
        first: Save,
        before: BeforeReboot,
    ) -> Result<()> {
        self.saved(Some(op), first, false).await?;
        self.capture_last_instance(op).await?;
        self.complete_phase(op, VrPhase::Preparing).await?;
        self.stop_vr_stack(op).await?;
        let marker = self.external(op, self.deps.boot_marker()).await?;
        self.set_status(Some(op), |state| VrStatus {
            active_phases: Some(vec![VrPhase::RebootCommanded]),
            boot_marker: Some(marker),
            ..at(VrPhase::RebootCommanded, &state.status)
        })
        .await?;
        self.external(op, before()).await?;
        self.log.warn(
            "Requesting forced Windows reboot for hard recovery",
            json!({"operationId": op.id}),
        );
        self.external(op, self.deps.request_reboot()).await
    }

    async fn recover_after_reboot(&self, op: &Arc<Operation>) -> Result<()> {
        let config = &self.config.hard_recovery;
        self.complete_phase(op, VrPhase::AwaitingRwuAfterBoot)
            .await?;
        self.phase(
            op,
            VrPhase::WaitingForDesktop,
            self.sleep(op, config.desktop_settle_ms),
        )
        .await?;
        self.phase(op, VrPhase::WaitingForMatrix, async {
            let ready = self
                .wait_for(
                    op,
                    config.matrix_ready_timeout_ms,
                    config.matrix_ready_retry_delay_ms,
                    || async { Ok(self.deps.is_matrix_ready().await) },
                )
                .await?;
            if !ready {
                bail!("Matrix Coconut did not answer a VBAN-TEXT health query in time");
            }
            Ok(())
        })
        .await?;
        let instance_id = self.state().status.instance_id.clone();
        let rejoined = self.start_vr_stack(op, instance_id.as_deref()).await?;
        self.finish(op, rejoined).await
    }

    /// Turns an error into the failed status. An abort already has its own final status.
    async fn report_failure(&self, op: &Arc<Operation>, result: Result<()>) -> Result<()> {
        if let Err(error) = &result
            && !error.is::<Aborted>()
        {
            self.fail(Some(op), describe(error)).await;
        }
        result
    }

    /// `rejoined` is `None` when there was no instance to rejoin.
    async fn finish(&self, op: &Arc<Operation>, rejoined: Option<bool>) -> Result<()> {
        let warning = match rejoined {
            _ if op.action == VrAction::Start => None,
            Some(true) => None,
            Some(false) => {
                Some("VRChat started, but rejoining the previous instance was not confirmed")
            }
            None => Some("Last VRChat instance was unavailable; VRChat launched normally"),
        };
        let phase = if warning.is_some() {
            VrPhase::CompletedWithWarning
        } else {
            VrPhase::Completed
        };
        self.set_status(Some(op), |state| VrStatus {
            reason: warning.map(Into::into),
            ..at(phase, &state.status)
        })
        .await
    }

    // ---- Stack steps ----

    async fn capture_last_instance(&self, op: &Arc<Operation>) -> Result<Option<String>> {
        let instance_id = match self.external(op, self.deps.find_last_instance()).await {
            Err(error) if error.is::<Aborted>() => return Err(error),
            Err(error) => {
                self.log.warn(
                    "Could not read last VRChat instance; recovery will launch normally",
                    json!({"error": describe(&error)}),
                );
                None
            }
            Ok(None) => {
                self.log.warn(
                    "No last VRChat instance found; recovery will launch normally",
                    json!(null),
                );
                None
            }
            Ok(found) => found,
        };
        self.set_status(Some(op), |state| VrStatus {
            instance_id: instance_id.clone(),
            ..state.status.clone()
        })
        .await?;
        Ok(instance_id)
    }

    async fn stop_vr_stack(&self, op: &Arc<Operation>) -> Result<()> {
        let mut names = vec![
            "VRChat",
            "OyasumiVR",
            "vrstartup",
            "vrmonitor",
            "vrserver",
            "vrcompositor",
            "vrdashboard",
        ];
        // Soft recovery also restarts Steam, which closes any Steam dialog (a failed launch, a
        // cloud sync conflict) that would otherwise wait for someone at the desk.
        if op.action == VrAction::SoftRecover {
            names.extend(["steam", "steamwebhelper"]);
        }
        let config = &self.config.vr_chat_recovery;
        self.phase(op, VrPhase::StoppingVrStack, async {
            self.external(op, self.deps.stop(&names)).await?;
            self.sleep(
                op,
                config
                    .vr_chat_exit_wait_ms
                    .max(config.steam_vr_exit_wait_ms),
            )
            .await
        })
        .await
    }

    async fn start_vr_stack(
        &self,
        op: &Arc<Operation>,
        instance_id: Option<&str>,
    ) -> Result<Option<bool>> {
        self.start_steam(op).await?;
        self.start_steam_vr(op).await?;
        // VRChat does not depend on OyasumiVR, so a failing OyasumiVR counts only once VRChat is
        // through.
        let (oyasumi, rejoined) = tokio::try_join!(
            biased;
            async { Ok(self.start_oyasumi(op).await) },
            self.start_vrchat_and_rejoin(op, instance_id),
        )?;
        oyasumi?;
        Ok(rejoined)
    }

    async fn start_steam(&self, op: &Arc<Operation>) -> Result<()> {
        let config = &self.config.vr_stack_startup;
        self.phase(op, VrPhase::WaitingForSteam, async {
            if self.all_running(op, &["steam"]).await? {
                return Ok(());
            }
            self.external(op, self.deps.launch_steam_client()).await?;
            // A launch command sent while Steam is still bootstrapping can start a second client,
            // so wait for its web helper and give the client time to settle.
            let ready = self
                .wait_for(
                    op,
                    config.steam_ready_timeout_ms,
                    config.retry_delay_ms,
                    || self.all_running(op, &["steam", "steamwebhelper"]),
                )
                .await?;
            if !ready {
                bail!("Steam did not become ready in time");
            }
            self.sleep(op, config.steam_settle_ms).await
        })
        .await
    }

    async fn start_steam_vr(&self, op: &Arc<Operation>) -> Result<()> {
        let app = SteamApp {
            name: "SteamVR",
            id: &self.config.vr_chat_recovery.steam_vr_app_id,
            args: &[],
            processes: &["vrmonitor", "vrserver"],
            ready_timeout_ms: self.config.vr_stack_startup.steam_vr_ready_timeout_ms,
        };
        self.phase(op, VrPhase::WaitingForSteamVr, async {
            // SteamVR can start again by itself after it is stopped. Launching it a second time
            // only makes Steam show a "Game already running" dialog.
            if self.all_running(op, app.processes).await? || self.launch(op, &app).await? {
                return Ok(());
            }
            bail!("SteamVR did not become ready in time")
        })
        .await
    }

    async fn start_oyasumi(&self, op: &Arc<Operation>) -> Result<()> {
        let app = SteamApp {
            name: "OyasumiVR",
            id: &self.config.vr_chat_recovery.oyasumi_vr_app_id,
            args: &[],
            processes: &["oyasumivr"],
            ready_timeout_ms: self.config.vr_stack_startup.oyasumi_ready_timeout_ms,
        };
        self.phase(op, VrPhase::WaitingForOyasumi, async {
            if self.all_running(op, app.processes).await? || self.launch(op, &app).await? {
                return Ok(());
            }
            bail!("OyasumiVR did not become ready in time")
        })
        .await
    }

    async fn start_vrchat_and_rejoin(
        &self,
        op: &Arc<Operation>,
        instance_id: Option<&str>,
    ) -> Result<Option<bool>> {
        let config = &self.config.vr_stack_startup;
        let args: Vec<String> = instance_id.map(launch_url).into_iter().collect();
        let app = SteamApp {
            name: "VRChat",
            id: &self.config.vr_chat_recovery.vr_chat_app_id,
            args: &args,
            processes: &["vrchat"],
            ready_timeout_ms: config
                .vr_chat_join_timeout_ms
                .div_ceil(config.max_launch_attempts.max(1).into()),
        };
        let launched_at = SystemTime::now();
        self.phase(op, VrPhase::LaunchingVrChat, async {
            if !self.launch(op, &app).await? {
                bail!("VRChat did not start in time");
            }
            Ok(())
        })
        .await?;
        let Some(instance_id) = instance_id else {
            return Ok(None);
        };
        let rejoined = self.wait_for(
            op,
            config.vr_chat_join_timeout_ms,
            config.retry_delay_ms,
            || self.deps.has_joined_since(instance_id, launched_at),
        );
        self.phase(op, VrPhase::VerifyingRejoin, rejoined)
            .await
            .map(Some)
    }

    /// Launches an app through Steam until its processes run. False when every attempt failed.
    async fn launch(&self, op: &Arc<Operation>, app: &SteamApp<'_>) -> Result<bool> {
        let config = &self.config.vr_stack_startup;
        for attempt in 1..=config.max_launch_attempts {
            self.set_status(Some(op), |state| VrStatus {
                attempt: Some(attempt),
                ..state.status.clone()
            })
            .await?;
            if attempt > 1 && self.all_running(op, app.processes).await? {
                return Ok(true);
            }
            let launched = self.external(op, self.deps.launch_steam_app(app.id, app.args));
            if let Err(error) = launched.await {
                if error.is::<Aborted>() {
                    return Err(error);
                }
                self.log.warn(
                    &format!("{} launch command failed", app.name),
                    json!({"attempt": attempt, "error": describe(&error)}),
                );
            }
            let ready = self.wait_for(op, app.ready_timeout_ms, config.retry_delay_ms, || {
                self.all_running(op, app.processes)
            });
            if ready.await? {
                return Ok(true);
            }
            if attempt < config.max_launch_attempts {
                self.log.warn(
                    &format!("{} launch attempt failed; retrying", app.name),
                    json!({"attempt": attempt}),
                );
                self.external(op, self.deps.stop(app.processes)).await?;
                self.sleep(op, config.retry_delay_ms).await?;
            }
        }
        Ok(false)
    }

    /// Repeats `check` until it is true. A failing check counts as "not yet".
    async fn wait_for<F: Future<Output = Result<bool>> + Send>(
        &self,
        op: &Arc<Operation>,
        timeout_ms: u64,
        retry_delay_ms: u64,
        check: impl Fn() -> F + Send,
    ) -> Result<bool> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() <= deadline {
            match self.external(op, check()).await {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(error) if error.is::<Aborted>() => return Err(error),
                Err(error) => self.log.warn(
                    "Recovery readiness check failed; will retry",
                    json!({"error": describe(&error)}),
                ),
            }
            self.sleep(op, retry_delay_ms).await?;
        }
        Ok(false)
    }

    async fn all_running(&self, op: &Arc<Operation>, names: &[&str]) -> Result<bool> {
        let running = self.external(op, self.deps.running(names)).await?;
        Ok(running.len() == names.len())
    }

    async fn sleep(&self, op: &Arc<Operation>, ms: u64) -> Result<()> {
        self.external(op, async {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        })
        .await
    }

    /// Waits for `work`, but gives it up as soon as the operation is aborted.
    async fn external<T>(
        &self,
        op: &Arc<Operation>,
        work: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        if op.aborted.is_cancelled() || !self.state().is_active(op) {
            return Err(Aborted.into());
        }
        tokio::select! {
            biased;
            () = op.aborted.cancelled() => Err(Aborted.into()),
            result = work => result,
        }
    }

    // ---- Status ----

    fn this(&self) -> Arc<Self> {
        self.this.upgrade().expect("self is borrowed, so it lives")
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shows `phase` as active while `work` runs, and as completed when it succeeds.
    async fn phase<T>(
        &self,
        op: &Arc<Operation>,
        phase: VrPhase,
        work: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        self.set_status(Some(op), |state| {
            state.start_phase(phase);
            VrStatus {
                phase,
                ..state.with_active_phases()
            }
        })
        .await?;
        let result = work.await;
        let succeeded = result.is_ok();
        self.set_status(Some(op), |state| {
            state.end_phase(phase);
            let mut next = state.with_active_phases();
            if succeeded {
                complete(&mut next, phase);
            }
            next
        })
        .await?;
        result
    }

    async fn complete_phase(&self, op: &Arc<Operation>, phase: VrPhase) -> Result<()> {
        self.set_status(Some(op), |state| {
            state.end_phase(phase);
            let mut next = state.with_active_phases();
            complete(&mut next, phase);
            next
        })
        .await
    }

    async fn fail(&self, op: Option<&Arc<Operation>>, reason: String) {
        // Saving a failure never fails itself.
        let _ = self
            .set_status(op, |state| failed(&state.status, reason))
            .await;
    }

    /// Changes the status and waits until it is journaled. Without effect when `op` no longer
    /// owns the status, or already ended.
    async fn set_status(
        &self,
        op: Option<&Arc<Operation>>,
        next: impl FnOnce(&mut State) -> VrStatus + Send,
    ) -> Result<()> {
        let (save, failing) = {
            let mut state = self.state();
            if op.is_some_and(|op| !state.is_active(op) || is_finished(&state, op)) {
                return Ok(());
            }
            let next = next(&mut state);
            let failing = next.phase == VrPhase::FailedNeedsAttention;
            (self.change(&mut state, op, next), failing)
        };
        self.saved(op, save, failing).await
    }

    /// Publishes a status and queues its journal write.
    fn change(&self, state: &mut State, op: Option<&Arc<Operation>>, next: VrStatus) -> Save {
        debug_assert!(op.is_none_or(|op| state.is_active(op)));
        state.status = VrStatus {
            updated_at: now_iso(),
            ..next
        };
        let status = &mut state.status;
        if is_terminal(status.phase) {
            status.active_phases = Some(Vec::new());
        }
        if !matches!(
            status.phase,
            VrPhase::FailedNeedsAttention | VrPhase::CompletedWithWarning
        ) {
            status.reason = None;
        }
        self.log.info("VR recovery status changed", json!(status));
        let _ = self.changes.send(status.clone());
        status.action?;

        let (done, save) = oneshot::channel();
        let previous = state.last_save.take();
        let deps = self.deps.clone();
        let snapshot = state.status.clone();
        state.last_save = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let _ = done.send(deps.save_status(snapshot).await);
        }));
        Some(save)
    }

    /// Waits for a journal write. A recovery without a journal could not be resumed or explained
    /// after a reboot, so a failed write ends the operation. `failing` marks the write of a
    /// failure, which has nothing left to stop.
    async fn saved(&self, op: Option<&Arc<Operation>>, save: Save, failing: bool) -> Result<()> {
        let Some(save) = save else { return Ok(()) };
        let save = async { save.await? };
        let result = match op {
            Some(op) => self.external(op, save).await,
            None => within_journal_timeout(save).await,
        };
        let Err(error) = result else { return Ok(()) };

        let reason = format!("Could not save recovery journal: {}", describe(&error));
        let failure = {
            let mut state = self.state();
            if op.is_some_and(|op| !state.is_active(op))
                || error.is::<Aborted>() && state.status.phase == VrPhase::FailedNeedsAttention
            {
                return Ok(());
            }
            let next = failed(&state.status, reason.clone());
            let failure = self.change(&mut state, op, next);
            if let Some(op) = op {
                op.aborted.cancel();
            }
            failure
        };
        self.log.error(
            "Could not save recovery journal",
            json!({"error": describe(&error)}),
        );
        if let Some(failure) = failure
            && let Err(error) = within_journal_timeout(async { failure.await? }).await
        {
            self.log.error(
                "Could not persist recovery failure",
                json!({"error": describe(&error)}),
            );
        }
        if failing {
            Ok(())
        } else {
            Err(anyhow!(reason))
        }
    }
}

#[async_trait]
impl VrRecovery for VrRecoveryService {
    fn status(&self) -> VrStatus {
        self.state().status.clone()
    }

    fn subscribe(&self) -> broadcast::Receiver<VrStatus> {
        self.changes.subscribe()
    }

    async fn prepare(&self, action: VrAction, operation_id: &str) -> VrRequestResult {
        if operation_id.is_empty() {
            return rejected("operation ID is required");
        }
        if !self.is_enabled(action) {
            return rejected(format!("{} is disabled", kebab(action)));
        }
        let (op, save) = {
            let mut state = self.state();
            if state.is_operation(operation_id) {
                return if state.status.action == Some(action) {
                    accepted(operation_id)
                } else {
                    rejected("operation ID belongs to a different recovery action")
                };
            }
            if state.is_reboot_pending() {
                return state.busy();
            }
            let op = self.begin(&mut state, operation_id, action);
            let next = first_status(&mut state, &op, true);
            let save = self.change(&mut state, Some(&op), next);
            (op, save)
        };
        answer(operation_id, self.saved(Some(&op), save, false).await)
    }

    async fn report_external_phase(
        &self,
        operation_id: &str,
        phase: VrPhase,
        completed: bool,
    ) -> VrRequestResult {
        let (op, already_completed) = {
            let state = self.state();
            let op = state.active.clone().filter(|op| op.id == operation_id);
            let Some(op) = op.filter(|_| !is_terminal(state.status.phase)) else {
                return rejected("operation ID does not match the running recovery");
            };
            let done = state.status.completed_phases.as_ref();
            (op, done.is_some_and(|done| done.contains(&phase)))
        };
        if completed {
            return answer(operation_id, self.complete_phase(&op, phase).await);
        }
        if already_completed {
            return accepted(operation_id);
        }
        let result = self
            .set_status(Some(&op), |state| {
                let preparation = initial_phase(op.action);
                state.end_phase(preparation);
                state.start_phase(phase);
                let mut next = VrStatus {
                    phase,
                    ..state.with_active_phases()
                };
                complete(&mut next, preparation);
                next
            })
            .await;
        answer(operation_id, result)
    }

    async fn start_vrchat(&self, operation_id: Option<String>) -> VrRequestResult {
        self.run_local(VrAction::Start, operation_id).await
    }

    async fn recover_last_instance(&self, operation_id: Option<String>) -> VrRequestResult {
        self.run_local(VrAction::SoftRecover, operation_id).await
    }

    async fn hard_recover(&self, operation_id: String, before: BeforeReboot) -> VrRequestResult {
        if !self.is_enabled(VrAction::HardRecover) {
            return rejected("hard recovery is disabled");
        }
        let (op, save) = match self.claim(VrAction::HardRecover, &operation_id) {
            Ok(claimed) => claimed,
            Err(answer) => return answer,
        };
        let this = self.this();
        self.spawn(op.clone(), async move {
            let result = this.prepare_reboot(&op, save, before).await;
            this.report_failure(&op, result).await
        });
        accepted(&operation_id)
    }

    async fn resume_hard_recovery(&self, operation_id: &str) -> VrRequestResult {
        let op = {
            let state = self.state();
            let status = &state.status;
            if operation_id.is_empty() || status.operation_id.as_deref() != Some(operation_id) {
                return rejected("operation ID does not match the pending recovery");
            }
            if status.action != Some(VrAction::HardRecover)
                || status.phase != VrPhase::AwaitingRwuAfterBoot
            {
                return rejected(format!(
                    "recovery is not awaiting resume ({})",
                    kebab(status.phase)
                ));
            }
            let Some(op) = state.active.clone().filter(|op| op.id == operation_id) else {
                return rejected("recovery is already active");
            };
            if op.running.swap(true, Ordering::Relaxed) {
                return state.busy();
            }
            op
        };
        let this = self.this();
        self.spawn(op.clone(), async move {
            let result = this.recover_after_reboot(&op).await;
            this.report_failure(&op, result).await
        });
        accepted(operation_id)
    }

    async fn cancel(&self, operation_id: Option<&str>, reason: Option<&str>) -> VrRequestResult {
        let reason = reason.filter(|reason| !reason.is_empty());
        let (cancelled, save) = {
            let mut state = self.state();
            if operation_id.is_some_and(|id| !id.is_empty() && !state.is_operation(id)) {
                return rejected("operation ID does not match the running recovery");
            }
            let cancelled = state.abort_active();
            let next = match reason {
                Some(reason) => failed(&state.status, reason.into()),
                None => at(VrPhase::Idle, &state.status),
            };
            (cancelled, self.change(&mut state, None, next))
        };
        let result = self.saved(None, save, reason.is_some()).await;
        VrRequestResult {
            operation_id: cancelled.map(|op| op.id.clone()),
            ..answer("", result)
        }
    }
}

struct SteamApp<'a> {
    name: &'a str,
    id: &'a str,
    args: &'a [String],
    /// Lowercased. The app is ready when all of them run.
    processes: &'a [&'a str],
    ready_timeout_ms: u64,
}

async fn within_journal_timeout(save: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::time::timeout(JOURNAL_TIMEOUT, save)
        .await
        .map_err(|_| anyhow!("Recovery journal save timed out"))?
}

/// The status of a new operation, which starts with nothing left from the previous one.
fn first_status(state: &mut State, op: &Operation, prepared: bool) -> VrStatus {
    let phase = initial_phase(op.action);
    state.start_phase(phase);
    VrStatus {
        operation_id: Some(op.id.clone()),
        action: Some(op.action),
        phase,
        active_phases: Some(state.active_phases.clone()),
        completed_phases: Some(Vec::new()),
        prepared: Some(prepared),
        ..Default::default()
    }
}

fn at(phase: VrPhase, status: &VrStatus) -> VrStatus {
    VrStatus {
        phase,
        ..status.clone()
    }
}

fn failed(status: &VrStatus, reason: String) -> VrStatus {
    VrStatus {
        reason: Some(reason),
        ..at(VrPhase::FailedNeedsAttention, status)
    }
}

fn complete(status: &mut VrStatus, phase: VrPhase) {
    let completed = status.completed_phases.get_or_insert_default();
    if !completed.contains(&phase) {
        completed.push(phase);
    }
}

fn is_finished(state: &State, op: &Operation) -> bool {
    state.status.operation_id.as_ref() == Some(&op.id) && is_terminal(state.status.phase)
}

fn is_terminal(phase: VrPhase) -> bool {
    matches!(
        phase,
        VrPhase::Idle
            | VrPhase::Completed
            | VrPhase::CompletedWithWarning
            | VrPhase::FailedNeedsAttention
    )
}

fn initial_phase(action: VrAction) -> VrPhase {
    match action {
        VrAction::Start => VrPhase::Starting,
        VrAction::SoftRecover => VrPhase::SoftRecovering,
        VrAction::HardRecover => VrPhase::Preparing,
    }
}

fn launch_url(instance_id: &str) -> String {
    format!("vrchat://launch?ref=vrchat.com&id={instance_id}")
}

/// An action or phase as it appears in the JSON.
fn kebab(value: impl serde::Serialize) -> String {
    json!(value).as_str().unwrap_or_default().to_owned()
}

fn describe(error: &anyhow::Error) -> String {
    format!("Error: {error:#}")
}

fn accepted(id: &str) -> VrRequestResult {
    VrRequestResult {
        accepted: true,
        operation_id: Some(id.into()),
        reason: None,
    }
}

fn rejected(reason: impl Into<String>) -> VrRequestResult {
    VrRequestResult {
        accepted: false,
        operation_id: None,
        reason: Some(reason.into()),
    }
}

fn answer(id: &str, result: Result<()>) -> VrRequestResult {
    match result {
        Ok(()) => accepted(id),
        Err(error) => rejected(describe(&error)),
    }
}

#[cfg(test)]
mod tests;
