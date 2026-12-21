//! Builds new commits of the deployed branch and hands the executables to `apply-update.ps1`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{sync::Notify, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{
    config::UpdaterConfig,
    install::{self, DEPLOYED_REVISION, SERVICE_EXE, TRAY_EXE, UPDATE_FAILED, git, ps},
    logger::{Logger, local_date, now_iso},
    process::launch_detached,
    types::{Notifier, UpdateChecks},
};

const UPDATE_COMPLETED: &str = ".update-completed.json";
const TIMER: &str = "timer";

pub struct Updater {
    config: UpdaterConfig,
    task_name: String,
    data_dir: PathBuf,
    notifier: Arc<dyn Notifier>,
    on_restart: Arc<dyn Fn() + Send + Sync>,
    log: Logger,
    status: Mutex<Status>,
    requested: Notify,
    stopped: CancellationToken,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    active: bool,
    check_in_progress: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_check_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_check_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_check_finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_check_result: Option<&'static str>,
}

impl Updater {
    /// `on_restart` must shut the service down: the new version starts once this process ended.
    pub fn new(
        config: UpdaterConfig,
        task_name: String,
        data_dir: &Path,
        notifier: Arc<dyn Notifier>,
        on_restart: Arc<dyn Fn() + Send + Sync>,
        log: &Logger,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            task_name,
            data_dir: data_dir.into(),
            notifier,
            on_restart,
            log: log.child("updater"),
            status: Mutex::default(),
            requested: Notify::new(),
            stopped: CancellationToken::new(),
        })
    }

    pub fn start(self: &Arc<Self>) {
        if !self.config.enabled {
            return self.log.info("Updater disabled", Value::Null);
        }
        if !is_installed(&self.config.install_dir) {
            return self.log.info(
                "Updater inactive outside the installation",
                json!({"installDir": self.config.install_dir}),
            );
        }
        self.status().active = true;
        let this = self.clone();
        tokio::spawn(async move {
            let stopped = this.stopped.clone();
            let _ = stopped.run_until_cancelled(this.run()).await;
        });
    }

    pub fn stop(&self) {
        self.status().active = false;
        self.stopped.cancel();
    }

    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn run(&self) {
        let every = Duration::from_secs(self.config.check_every_minutes.max(1) * 60);
        let mut timer = tokio::time::interval(every);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = timer.tick() => {
                    self.request_check(TIMER);
                }
                () = self.requested.notified() => self.check().await,
            }
        }
    }

    async fn check(&self) {
        let reason = {
            let mut status = self.status();
            status.last_check_started_at = Some(now_iso());
            status.last_check_finished_at = None;
            status.last_check_result = None;
            status.last_check_reason.clone().unwrap_or_default()
        };
        self.log
            .info("Update check started", json!({"reason": reason}));

        let result = match self.build_update(&reason).await {
            Ok(Some(update)) => self.hand_over(&update),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            let error = format!("{error:#}");
            self.log
                .error("Update check failed", json!({"error": error}));
            self.status().last_check_result = Some("failed");
            let summary: String = error.chars().take(180).collect();
            self.notifier.send("RaphiiWinUtils update failed", &summary);
        }
        let mut status = self.status();
        status.last_check_finished_at = Some(now_iso());
        status.check_in_progress = false;
    }

    /// Builds the branch when it is ahead of the deployed revision.
    async fn build_update(&self, reason: &str) -> Result<Option<Update>> {
        let install_dir = &self.config.install_dir;
        let source = match install::ensure_source(&self.config).await {
            Ok(source) => source,
            Err(error) => {
                self.log.warn(
                    "Update source is not available yet",
                    json!({"error": format!("{error:#}")}),
                );
                self.status().last_check_result = Some("source-unavailable");
                return Ok(None);
            }
        };
        git(&["fetch", "--prune", "origin"], &source).await?;
        let branch = format!("origin/{}", self.config.branch);
        let revision = git(&["rev-parse", &branch], &source).await?;
        let revision = revision.stdout.trim().to_owned();
        let deployed = read_revision(&install_dir.join(DEPLOYED_REVISION));
        if deployed.as_ref() == Some(&revision) {
            self.status().last_check_result = Some("no-update");
            return Ok(None);
        }
        // Retrying on the timer would restart the service every time without getting further.
        if reason == TIMER
            && read_revision(&install_dir.join(UPDATE_FAILED)).as_ref() == Some(&revision)
        {
            self.log.warn(
                "Skipping a revision that could not be installed",
                json!({"revision": revision}),
            );
            self.status().last_check_result = Some("failed");
            return Ok(None);
        }

        self.status().last_check_result = Some("update-available");
        self.log.info(
            "Update available",
            json!({"deployed": deployed, "remote": revision}),
        );
        self.notifier
            .send("RaphiiWinUtils", "Update found. Building new version.");
        git(&["reset", "--hard", &branch], &source).await?;
        let build = install::build(&source).await?;
        Ok(Some(Update { revision, build }))
    }

    fn hand_over(&self, update: &Update) -> Result<()> {
        let install_dir = &self.config.install_dir;
        let log_name = format!("update-{}.log", local_date());
        let script = apply_script(
            std::process::id(),
            install_dir,
            update,
            &self.data_dir.join("logs").join(log_name),
            &start_command(&self.task_name, install_dir),
        );
        run_apply_script(install_dir, &script)?;
        self.log.info(
            "Update built, restarting",
            json!({"revision": update.revision}),
        );
        self.status().active = false;
        (self.on_restart)();
        Ok(())
    }
}

impl UpdateChecks for Updater {
    fn status(&self) -> Value {
        json!(*self.status())
    }

    fn request_check(&self, reason: &str) -> bool {
        let mut status = self.status();
        if !status.active {
            return false;
        }
        if status.check_in_progress {
            self.log.info(
                "Update check request ignored because a check is already running",
                json!({"reason": reason, "currentReason": status.last_check_reason}),
            );
            return false;
        }
        status.check_in_progress = true;
        status.last_check_reason = Some(reason.into());
        self.requested.notify_one();
        true
    }
}

/// Tells the user how the update went that restarted the service.
pub fn notify_completed(config: &UpdaterConfig, notifier: &dyn Notifier, log: &Logger) {
    if !is_installed(&config.install_dir) {
        return;
    }
    if let Some((title, body)) = take_outcome(&config.install_dir) {
        notifier.send(title, &body);
        log.child("updater")
            .info("Update outcome notification sent", json!({"body": body}));
    }
}

fn take_outcome(install_dir: &Path) -> Option<(&'static str, String)> {
    let short = |revision: &str| revision.chars().take(7).collect::<String>();
    let marker = install_dir.join(UPDATE_COMPLETED);
    if let Ok(text) = fs::read_to_string(&marker) {
        let _ = fs::remove_file(marker);
        let completion: Value =
            serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
        let body = match completion["revision"].as_str() {
            Some(revision) => format!("Updated to {} and restarted successfully.", short(revision)),
            None => "Updated and restarted successfully.".into(),
        };
        return Some(("RaphiiWinUtils update complete", body));
    }
    let failed = read_revision(&install_dir.join(UPDATE_FAILED))?;
    let body = format!(
        "Could not install {}. The previous version is still running.",
        short(&failed)
    );
    Some(("RaphiiWinUtils update failed", body))
}

fn is_installed(install_dir: &Path) -> bool {
    let normalize = |path: &Path| {
        let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
        path.trim_end_matches('\\').to_owned()
    };
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(normalize))
        .is_some_and(|dir| dir == normalize(install_dir))
}

/// PowerShell writes these files with a byte order mark.
fn read_revision(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let revision = text.trim_start_matches('\u{feff}').trim();
    (!revision.is_empty()).then(|| revision.to_owned())
}

struct Update {
    revision: String,
    /// Holds the new executables.
    build: PathBuf,
}

fn run_apply_script(install_dir: &Path, script: &str) -> Result<()> {
    let path = install_dir.join("apply-update.ps1");
    fs::write(&path, script)?;
    launch_detached(
        "powershell.exe",
        &[
            "-NoProfile".as_ref(),
            "-ExecutionPolicy".as_ref(),
            "Bypass".as_ref(),
            "-File".as_ref(),
            path.as_os_str(),
        ],
    )
}

/// Starts the task, or the service itself when the task is missing or disabled.
fn start_command(task_name: &str, install_dir: &Path) -> String {
    format!(
        "try {{ Start-ScheduledTask -TaskName {} -ErrorAction Stop }} catch {{ Start-Process -FilePath {} -WorkingDirectory {} }}",
        ps(task_name),
        ps(install_dir.join(SERVICE_EXE)),
        ps(install_dir)
    )
}

/// The old executables are moved aside first, because that works while they run and keeps the
/// task's watchdog trigger from starting the old version during the swap.
fn apply_script(
    pid: u32,
    install_dir: &Path,
    update: &Update,
    log_path: &Path,
    start: &str,
) -> String {
    format!(
        "$pidToWait = {pid}
$install = {}
$build = {}
$revision = {}
$logPath = {}
$names = {}, {}
$completed = Join-Path $install {}
$failed = Join-Path $install {}
$deployed = Join-Path $install {}
function Start-Installed {{ {start} }}
{APPLY_BODY}",
        ps(install_dir),
        ps(&update.build),
        ps(&update.revision),
        ps(log_path),
        ps(SERVICE_EXE),
        ps(TRAY_EXE),
        ps(UPDATE_COMPLETED),
        ps(UPDATE_FAILED),
        ps(DEPLOYED_REVISION),
    )
}

const APPLY_BODY: &str = r#"$ErrorActionPreference = 'Stop'
# Whoever waits for the update reads this log meanwhile, which can lock it for a moment.
function Write-UpdateLog([string]$message) {
  $line = (Get-Date).ToString('o') + ' ' + $message
  foreach ($attempt in 1..20) {
    try { Add-Content -LiteralPath $logPath -Value $line; return } catch { Start-Sleep -Milliseconds 100 }
  }
}

$failure = $null
$moved = @()
try {
  New-Item -ItemType Directory -Path (Split-Path -Parent $logPath) -Force | Out-Null
  Write-UpdateLog "Waiting for process $pidToWait"
  Wait-Process -Id $pidToWait -Timeout 60 -ErrorAction SilentlyContinue
  foreach ($name in $names) {
    $exe = Join-Path $install $name
    if (Test-Path -LiteralPath $exe) {
      if (Test-Path -LiteralPath "$exe.old") { Remove-Item -LiteralPath "$exe.old" -Force }
      Move-Item -LiteralPath $exe -Destination "$exe.old"
      $moved += $exe
    }
  }
  $paths = $moved + ($moved | ForEach-Object { "$_.old" })
  $running = @(Get-Process | Where-Object { $_.Path -in $paths })
  if ($running) {
    Write-UpdateLog 'Stopping what still runs from the old version'
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 10
  }
  Write-UpdateLog 'Copying executables'
  foreach ($name in $names) {
    Copy-Item -LiteralPath (Join-Path $build $name) -Destination (Join-Path $install $name)
  }
  @{ revision = $revision; completedAt = (Get-Date).ToString('o') } | ConvertTo-Json -Compress | Set-Content -LiteralPath $completed -Encoding UTF8
  Set-Content -LiteralPath $deployed -Value $revision -Encoding UTF8
  Remove-Item -LiteralPath $failed -Force -ErrorAction SilentlyContinue
} catch {
  $failure = $_
  foreach ($exe in $moved) {
    foreach ($attempt in 1..10) {
      try { Move-Item -LiteralPath "$exe.old" -Destination $exe -Force; break }
      catch { Write-UpdateLog "Could not restore ${exe}: $_"; Start-Sleep -Milliseconds 500 }
    }
  }
  Remove-Item -LiteralPath $completed -Force -ErrorAction SilentlyContinue
  try { Set-Content -LiteralPath $failed -Value $revision -Encoding UTF8 } catch { }
}

try {
  Write-UpdateLog 'Starting service'
  Start-Installed
} catch {
  if (-not $failure) { $failure = $_ }
}
if ($failure) {
  Write-UpdateLog ('Update handoff failed: ' + $failure.Exception.ToString())
  exit 1
}
Write-UpdateLog "Update handoff complete, revision $revision"
"#;

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[derive(Default)]
    struct Toasts(Mutex<Vec<String>>);

    impl Notifier for Toasts {
        fn send(&self, title: &str, body: &str) {
            self.0.lock().unwrap().push(format!("{title}: {body}"));
        }
    }

    fn updater(install_dir: &Path, repo_url: &str, toasts: Arc<Toasts>) -> Arc<Updater> {
        let config = UpdaterConfig {
            enabled: true,
            repo_url: repo_url.into(),
            branch: "main".into(),
            install_dir: install_dir.into(),
            check_every_minutes: 15,
        };
        let task = "rwu-test-missing-task".into();
        let log = Logger::stderr();
        Updater::new(config, task, install_dir, toasts, Arc::new(|| {}), &log)
    }

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let output = Command::new("git")
            .args(identity)
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    #[tokio::test]
    async fn builds_a_pushed_commit_once_it_differs_from_the_deployed_one() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, work) = (dir.path().join("origin.git"), dir.path().join("work"));
        let install_dir = dir.path().join("install");
        fs::create_dir_all(work.join("src/bin")).unwrap();
        fs::create_dir_all(&install_dir).unwrap();
        run_git(dir.path(), &["init", "--bare", "-b", "main", "origin.git"]);
        run_git(&work, &["init", "-b", "main"]);
        let manifest = "[package]\nname = \"dummy\"\nedition = \"2024\"\n[workspace]\n";
        fs::write(work.join("Cargo.toml"), manifest).unwrap();
        for exe in [SERVICE_EXE, TRAY_EXE] {
            let source = work.join("src/bin").join(exe.replace(".exe", ".rs"));
            fs::write(source, "fn main() {}").unwrap();
        }
        let commit = || {
            run_git(&work, &["add", "."]);
            run_git(&work, &["commit", "-m", "x", "--no-verify"]);
            let origin = origin.to_str().unwrap();
            run_git(&work, &["push", "--no-verify", origin, "main"]);
            run_git(&work, &["rev-parse", "HEAD"])
        };
        let first = commit();

        let toasts = Arc::new(Toasts::default());
        let updater = updater(&install_dir, origin.to_str().unwrap(), toasts.clone());
        fs::write(
            install_dir.join(DEPLOYED_REVISION),
            format!("\u{feff}{first}\r\n"),
        )
        .unwrap();
        assert!(updater.build_update(TIMER).await.unwrap().is_none());
        assert_eq!(updater.status().last_check_result, Some("no-update"));
        assert!(toasts.0.lock().unwrap().is_empty());

        fs::write(work.join("note"), "x").unwrap();
        let second = commit();
        let update = updater.build_update(TIMER).await.unwrap().unwrap();
        assert_eq!(update.revision, second);
        assert!(update.build.join(TRAY_EXE).is_file());
        assert!(install_dir.join("source/note").is_file());
        assert_eq!(toasts.0.lock().unwrap().len(), 1);

        fs::write(install_dir.join(UPDATE_FAILED), &second).unwrap();
        assert!(updater.build_update(TIMER).await.unwrap().is_none());
        assert!(updater.build_update("api").await.unwrap().is_some());

        fs::write(work.join("src/bin/RaphiiWinUtils.rs"), "broken").unwrap();
        commit();
        updater.check().await;
        let status = UpdateChecks::status(&*updater);
        assert_eq!(status["lastCheckResult"], "failed");
        assert!(status["lastCheckFinishedAt"].is_string());
        let toasts = toasts.0.lock().unwrap();
        assert!(toasts.last().unwrap().contains("failed"), "{toasts:?}");
    }

    #[tokio::test]
    async fn reports_an_unreachable_repository() {
        let dir = tempfile::tempdir().unwrap();
        let updater = updater(dir.path(), "C:/rwu-test-no-such-repo", Arc::default());
        updater.check().await;
        let result = updater.status().last_check_result;
        assert_eq!(result, Some("source-unavailable"));
    }

    #[test]
    fn accepts_one_check_at_a_time_and_only_while_active() {
        let updater = updater(Path::new(r"C:\rwu-test"), "", Arc::default());
        assert!(!updater.request_check("api"));
        assert_eq!(
            UpdateChecks::status(&*updater),
            json!({"active": false, "checkInProgress": false})
        );
        updater.status().active = true;
        assert!(updater.request_check("api"));
        assert!(!updater.request_check("api"));
        updater.stop();
        updater.status().check_in_progress = false;
        assert!(!updater.request_check("api"));
    }

    #[test]
    fn announces_each_outcome() {
        let dir = tempfile::tempdir().unwrap();
        assert!(take_outcome(dir.path()).is_none());
        fs::write(dir.path().join(UPDATE_FAILED), "\u{feff}fedcba987\r\n").unwrap();
        assert!(take_outcome(dir.path()).unwrap().1.contains("fedcba9."));
        let completed = "\u{feff}{\"revision\":\"0123456789\"}";
        fs::write(dir.path().join(UPDATE_COMPLETED), completed).unwrap();
        let (_, body) = take_outcome(dir.path()).unwrap();
        assert_eq!(body, "Updated to 0123456 and restarted successfully.");
        assert!(!dir.path().join(UPDATE_COMPLETED).exists());
    }

    #[test]
    fn recognises_the_installation_directory() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap().to_str().unwrap();
        assert!(is_installed(Path::new(&format!(
            "{}\\",
            dir.to_uppercase()
        ))));
        assert!(!is_installed(Path::new(r"C:\Windows")));
    }

    struct Swap {
        dir: tempfile::TempDir,
        old: Vec<u8>,
        new: Vec<u8>,
    }

    impl Swap {
        /// An installation of copies of ping.exe, and a build of copies of whoami.exe.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let read = |name| fs::read(Path::new(r"C:\Windows\System32").join(name)).unwrap();
            let (old, new) = (read("ping.exe"), read("whoami.exe"));
            for (folder, exe) in [("it's installed", &old), ("build", &new)] {
                let folder = dir.path().join(folder);
                fs::create_dir(&folder).unwrap();
                fs::write(folder.join(SERVICE_EXE), exe).unwrap();
                fs::write(folder.join(TRAY_EXE), exe).unwrap();
            }
            let swap = Self { dir, old, new };
            fs::write(swap.installed(DEPLOYED_REVISION), "old-revision").unwrap();
            swap
        }

        fn installed(&self, name: &str) -> PathBuf {
            self.dir.path().join("it's installed").join(name)
        }

        /// Swaps while the old service runs and returns the update log.
        fn apply(&self, start: &str) -> String {
            let mut service = Command::new(self.installed(SERVICE_EXE))
                .args(["-n", "3", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // Ends only when the script stops it.
            let mut tray = Command::new(self.installed(TRAY_EXE))
                .args(["-n", "120", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let update = Update {
                revision: "0123456789".into(),
                build: self.dir.path().join("build"),
            };
            let log = self.dir.path().join(r"data\logs\update.log");
            let install_dir = self.dir.path().join("it's installed");
            let script = apply_script(service.id(), &install_dir, &update, &log, start);
            run_apply_script(&install_dir, &script).unwrap();
            assert!(service.wait().unwrap().success());
            assert!(!tray.wait().unwrap().success());
            for _ in 0..300 {
                let text = fs::read_to_string(&log).unwrap_or_default();
                if text.contains("Update handoff") {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("{}", fs::read_to_string(log).unwrap_or_default());
        }

        fn fake_start(&self) -> String {
            format!(
                "Set-Content -LiteralPath {} 1",
                ps(self.installed("started"))
            )
        }
    }

    #[test]
    fn the_handoff_swaps_the_executables_and_starts_the_service() {
        let swap = Swap::new();
        fs::write(swap.installed(UPDATE_FAILED), "older").unwrap();
        let log = swap.apply(&swap.fake_start());
        assert!(log.contains("Update handoff complete"), "{log}");
        for exe in [SERVICE_EXE, TRAY_EXE] {
            assert!(fs::read(swap.installed(exe)).unwrap() == swap.new);
        }
        let deployed = read_revision(&swap.installed(DEPLOYED_REVISION));
        assert_eq!(deployed.as_deref(), Some("0123456789"));
        assert!(swap.installed("started").exists());
        assert!(!swap.installed(UPDATE_FAILED).exists());
        let outcome = take_outcome(swap.installed("").as_path()).unwrap();
        assert!(outcome.1.contains("0123456"), "{outcome:?}");
    }

    #[test]
    fn a_failed_swap_restores_the_old_version_and_starts_it() {
        let swap = Swap::new();
        fs::remove_file(swap.dir.path().join("build").join(TRAY_EXE)).unwrap();
        let log = swap.apply(&swap.fake_start());
        assert!(log.contains("Update handoff failed: "), "{log}");
        for exe in [SERVICE_EXE, TRAY_EXE] {
            assert!(fs::read(swap.installed(exe)).unwrap() == swap.old);
        }
        let deployed = read_revision(&swap.installed(DEPLOYED_REVISION));
        assert_eq!(deployed.as_deref(), Some("old-revision"));
        assert!(swap.installed("started").exists());
        let failed = read_revision(&swap.installed(UPDATE_FAILED));
        assert_eq!(failed.as_deref(), Some("0123456789"));
        assert!(!swap.installed(UPDATE_COMPLETED).exists());
    }

    #[test]
    fn a_missing_task_falls_back_to_the_executable() {
        let swap = Swap::new();
        // The new "service" is whoami.exe, which exits at once.
        let start = start_command("rwu-test-missing-task", &swap.installed(""));
        let log = swap.apply(&start);
        assert!(log.contains("Update handoff complete"), "{log}");
    }
}
