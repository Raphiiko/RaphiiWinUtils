//! Installs this checkout into `installDir` and registers it with Windows.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::{
    config::{AppConfig, ControlConfig, UpdaterConfig},
    logger::Logger,
    process::{CommandResult, run_idle, run_ok},
};

pub const SERVICE_EXE: &str = "RaphiiWinUtils.exe";
pub const TRAY_EXE: &str = "RaphiiWinUtilsTray.exe";
pub const OVERLAY_EXE: &str = "RaphiiWinUtilsOverlay.exe";
pub const EXES: [&str; 3] = [SERVICE_EXE, TRAY_EXE, OVERLAY_EXE];
pub const DEPLOYED_REVISION: &str = ".deployed-revision";
/// Holds the revision whose swap failed, until an update succeeds.
pub const UPDATE_FAILED: &str = ".update-failed";

const BUILD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const VR_CLEANUP_TASK: &str = "RaphiiWinUtils VR Cleanup";
const HOOK_BEGIN: &str = "# BEGIN RaphiiWinUtils update check";
const HOOK_END: &str = "# END RaphiiWinUtils update check";
const HOOK_WATCHER: &str = "raphii-update-after-push.ps1";

/// Builds the checkout in the current directory, replaces the installation with it and starts it.
pub async fn install(config: &AppConfig, log: &Logger) -> Result<()> {
    let log = log.child("install");
    let checkout = std::env::current_dir()?;
    let install_dir = &config.updater.install_dir;
    let app_name = &config.notifications.app_name;

    log.info("Building", json!({"checkout": checkout}));
    let release = build(&checkout).await?;

    log.info("Deploying build", json!({"installDir": install_dir}));
    fs::create_dir_all(install_dir)?;
    // Without its launcher, the logon task cannot bring the Node service back during the swap.
    remove(&install_dir.join("RaphiiWinUtils.launch.vbs"))?;
    powershell(&stop_script(install_dir))
        .await
        .context("Could not stop the running installation")?;
    replace_executables(&release, install_dir)?;
    remove(&install_dir.join(UPDATE_FAILED))?;
    let head = git(&["rev-parse", "HEAD"], &checkout).await?;
    fs::write(
        install_dir.join(DEPLOYED_REVISION),
        format!("{}\n", head.stdout.trim()),
    )?;

    if let Err(error) = ensure_source(&config.updater).await {
        warn(&log, "Could not clone the update source yet", &error);
    }
    register_toast_app(app_name, install_dir)?;
    powershell(&shortcut_script(install_dir, app_name))
        .await
        .context("Could not create the Start menu shortcut")?;
    powershell(&logon_task_script(install_dir, app_name))
        .await
        .context("Could not register the logon task")?;
    if let Err(error) = powershell(&vr_cleanup_task_script()).await {
        warn(&log, "Could not register the VR cleanup task", &error);
    }
    if let Err(error) = install_push_hook(&config.control, &checkout).await {
        warn(&log, "Could not install the push update hook", &error);
    }
    powershell(&format!(
        "Start-ScheduledTask -TaskName {} -ErrorAction Stop",
        ps(app_name)
    ))
    .await
    .context("Could not start the installed service")?;
    for leftover in ["app", "helpers"] {
        if let Err(error) = remove(&install_dir.join(leftover)) {
            warn(&log, "Could not remove an old directory", &error.into());
        }
    }
    log.info("Install complete", Value::Null);
    Ok(())
}

/// Moves the old executables aside, because Windows still locks the file of a process that was just
/// stopped against writing and deleting.
fn replace_executables(release: &Path, install_dir: &Path) -> Result<()> {
    for exe in EXES {
        let target = install_dir.join(exe);
        if target.exists() {
            fs::rename(&target, install_dir.join(format!("{exe}.old")))
                .with_context(|| format!("Could not move the old {exe} aside"))?;
        }
        fs::copy(release.join(exe), target).with_context(|| format!("Could not copy {exe}"))?;
    }
    Ok(())
}

/// Builds a checkout and returns the directory that holds the executables.
pub async fn build(checkout: &Path) -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let on_path = std::env::var_os("PATH").unwrap_or_default();
    let cargo = std::env::split_paths(&on_path)
        .chain(var("CARGO_HOME").map(|home| home.join("bin")))
        .chain(var("USERPROFILE").map(|home| home.join(".cargo/bin")))
        .map(|dir| dir.join("cargo.exe"))
        .find(|cargo| cargo.is_file())
        .context("cargo.exe was not found")?;
    let target = checkout.join("target");
    // The user may be in VR while an update builds.
    run_idle(
        &cargo.to_string_lossy(),
        &[
            "build".as_ref(),
            "--release".as_ref(),
            "--quiet".as_ref(),
            "--target-dir".as_ref(),
            target.as_os_str(),
        ],
        Some(checkout),
        BUILD_TIMEOUT,
    )
    .await?;
    let release = target.join("release");
    for exe in EXES {
        if !release.join(exe).is_file() {
            bail!("The build did not produce {exe}");
        }
    }
    Ok(release)
}

pub async fn git(args: &[&str], cwd: &Path) -> Result<CommandResult> {
    run_ok("git", args, Some(cwd), COMMAND_TIMEOUT).await
}

/// The clone that updates are built from, made when missing.
pub async fn ensure_source(config: &UpdaterConfig) -> Result<PathBuf> {
    let source = config.install_dir.join("source");
    if !source.join(".git").exists() {
        remove(&source)?;
        let target = source.to_string_lossy();
        let args = [
            "clone",
            "--branch",
            &config.branch,
            &config.repo_url,
            &target,
        ];
        git(&args, &config.install_dir).await?;
    }
    Ok(source)
}

/// Gives the toasts their name and icon in Windows.
fn register_toast_app(app_name: &str, install_dir: &Path) -> Result<()> {
    let icon = install_dir.join("icon.png");
    image::load_from_memory(include_bytes!("../../tray/assets/tray-icon.ico"))?.save(&icon)?;
    crate::win::toast::register_app(app_name, &icon)
}

/// Quotes a PowerShell string literal.
pub fn ps(value: impl AsRef<std::ffi::OsStr>) -> String {
    format!("'{}'", value.as_ref().to_string_lossy().replace('\'', "''"))
}

async fn powershell(script: &str) -> Result<CommandResult> {
    let script = format!("$ErrorActionPreference = 'Stop'\n{script}");
    let args = [
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &script,
    ];
    run_ok("powershell.exe", &args, None, COMMAND_TIMEOUT).await
}

fn warn(log: &Logger, message: &str, error: &anyhow::Error) {
    log.warn(message, json!({"error": format!("{error:#}")}));
}

fn remove(path: &Path) -> io::Result<()> {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.or_else(|error| match error.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

fn stop_script(install_dir: &Path) -> String {
    format!(
        "$exes = {}
$node = {}
$helpers = {}
$running = @(Get-CimInstance Win32_Process | Where-Object {{
  $_.ExecutablePath -in $exes -or
  ($_.ExecutablePath -and $_.ExecutablePath.StartsWith($helpers, 'OrdinalIgnoreCase')) -or
  ($_.Name -eq 'node.exe' -and $_.CommandLine -and $_.CommandLine.IndexOf($node, [StringComparison]::OrdinalIgnoreCase) -ge 0)
}} | ForEach-Object {{ Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue }})
if ($running) {{
  $running | Stop-Process -Force -ErrorAction SilentlyContinue
  $running | Wait-Process -Timeout 10
}}",
        EXES.map(|exe| ps(install_dir.join(exe))).join(", "),
        ps(install_dir.join(r"app\src\main.ts")),
        ps(install_dir.join(r"helpers\")),
    )
}

fn shortcut_script(install_dir: &Path, app_name: &str) -> String {
    format!(
        "$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) {}))
$shortcut.TargetPath = {}
$shortcut.Arguments = '--manual'
$shortcut.WorkingDirectory = {}
$shortcut.IconLocation = {}
$shortcut.Save()",
        ps(format!("{app_name}.lnk")),
        ps(install_dir.join(SERVICE_EXE)),
        ps(install_dir),
        ps(format!("{},0", install_dir.join(TRAY_EXE).display())),
    )
}

/// The daily trigger repeats every minute, so a service that died comes back.
fn logon_task_script(install_dir: &Path, app_name: &str) -> String {
    format!(
        "$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute {} -WorkingDirectory {}
$logon = New-ScheduledTaskTrigger -AtLogOn -User $user
$watchdog = New-ScheduledTaskTrigger -Daily -At '00:00'
$watchdog.Repetition = (New-ScheduledTaskTrigger -Once -At '00:00' -RepetitionInterval (New-TimeSpan -Minutes 1) -RepetitionDuration (New-TimeSpan -Days 1)).Repetition
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -Hidden -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName {} -Action $action -Trigger @($logon, $watchdog) -Principal $principal -Settings $settings -Description {} -Force -ErrorAction Stop | Out-Null",
        ps(install_dir.join(SERVICE_EXE)),
        ps(install_dir),
        ps(app_name),
        ps(format!("{app_name} background service")),
    )
}

/// Registering needs elevation, so an existing task stays as it is.
fn vr_cleanup_task_script() -> String {
    format!(
        "if (Get-ScheduledTask -TaskName {name} -ErrorAction SilentlyContinue) {{ exit 0 }}
$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute \"$env:SystemRoot\\System32\\taskkill.exe\" -Argument '/F /T /IM VRChat.exe /IM OyasumiVR.exe /IM vrmonitor.exe /IM vrserver.exe'
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -Hidden -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName {name} -Action $action -Principal $principal -Settings $settings -Description 'Narrow elevated fallback for stopping a stuck VR stack' -Force -ErrorAction Stop | Out-Null",
        name = ps(VR_CLEANUP_TASK),
    )
}

/// Git has no client-side post-push hook, so pre-push starts a watcher that waits for the push.
async fn install_push_hook(control: &ControlConfig, checkout: &Path) -> Result<()> {
    if !control.enabled {
        return Ok(());
    }
    let hook = git(&["rev-parse", "--git-path", "hooks/pre-push"], checkout).await?;
    let hook = checkout.join(hook.stdout.trim());
    let dir = hook.parent().context("The hook path has no directory")?;
    fs::create_dir_all(dir)?;
    let endpoint = format!("http://{}:{}/update/check", control.host, control.port);
    fs::write(dir.join(HOOK_WATCHER), push_watcher_script(&endpoint))?;
    let existing = fs::read_to_string(&hook).unwrap_or_else(|_| "#!/bin/sh\n".into());
    fs::write(&hook, with_hook_block(&existing)?)?;
    Ok(())
}

fn with_hook_block(existing: &str) -> Result<String> {
    let block = Regex::new(&format!(r"(?s)\n?{HOOK_BEGIN}.*?{HOOK_END}\n?"))?;
    let others = block.replace(existing, "\n");
    Ok(format!(
        "{}\n\n{HOOK_BEGIN}
powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \"$(dirname \"$0\")/{HOOK_WATCHER}\" \"$PPID\" >/dev/null 2>&1 &
{HOOK_END}\n",
        others.trim_end()
    ))
}

fn push_watcher_script(endpoint: &str) -> String {
    format!(
        "param([int]$GitPushPid)
try {{ Wait-Process -Id $GitPushPid -ErrorAction SilentlyContinue }} catch {{ }}
Start-Sleep -Seconds 3
try {{ Invoke-RestMethod -Method Post -Uri {} | Out-Null }} catch {{ }}
",
        ps(endpoint)
    )
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    const DIR: &str = r"C:\rwu test\it's here";

    /// Stands in for the cmdlet that would change this PC, and prints what it was given.
    const FAKE_REGISTER: &str = r#"function Show-Registration($TaskName, $Action, $Trigger, $Principal, $Settings, $Description, [switch]$Force) {
  $repeat = @($Trigger | ForEach-Object { $_.Repetition.Interval }) -join ','
  Write-Host "$TaskName|$($Action.Execute)|$($Action.Arguments)|$($Action.WorkingDirectory)|$(@($Trigger).Count)|$repeat|$($Principal.RunLevel)|$($Settings.MultipleInstances)|$($Settings.ExecutionTimeLimit)|$($Settings.RestartCount)"
}
Set-Alias Register-ScheduledTask Show-Registration
"#;

    async fn registration(script: &str) -> String {
        let result = powershell(&format!("{FAKE_REGISTER}{script}")).await;
        result.unwrap().stdout.trim().into()
    }

    #[tokio::test]
    async fn the_logon_task_runs_the_executable_and_repeats_every_minute() {
        let script = logon_task_script(Path::new(DIR), "rwu-test-task");
        assert_eq!(
            registration(&script).await,
            format!(
                r"rwu-test-task|{DIR}\RaphiiWinUtils.exe||{DIR}|2|,PT1M|Limited|IgnoreNew|PT0S|3"
            )
        );
    }

    #[tokio::test]
    async fn the_vr_cleanup_task_is_elevated_and_leaves_steam_alone() {
        let script = vr_cleanup_task_script().replace(VR_CLEANUP_TASK, "rwu-test-cleanup");
        let shown = registration(&script).await;
        assert!(shown.starts_with("rwu-test-cleanup|"), "{shown}");
        assert!(
            shown.contains(r"\taskkill.exe|/F /T /IM VRChat.exe"),
            "{shown}"
        );
        assert!(shown.contains("|Highest|"), "{shown}");
        assert!(!shown.to_lowercase().contains("steam.exe"), "{shown}");
    }

    #[tokio::test]
    async fn the_shortcut_starts_the_service_manually() {
        let dir = tempfile::tempdir().unwrap();
        let folder = ps(dir.path());
        let script = shortcut_script(Path::new(DIR), "App")
            .replace("[Environment]::GetFolderPath('Programs')", &folder);
        assert!(script.contains(&folder));
        powershell(&script).await.unwrap();
        let read = format!(
            "$s = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path {folder} 'App.lnk')); \"$($s.TargetPath)|$($s.Arguments)|$($s.WorkingDirectory)|$($s.IconLocation)\""
        );
        assert_eq!(
            powershell(&read).await.unwrap().stdout.trim(),
            format!(r"{DIR}\RaphiiWinUtils.exe|--manual|{DIR}|{DIR}\RaphiiWinUtilsTray.exe,0")
        );
    }

    #[tokio::test]
    async fn stops_and_replaces_only_the_installation() {
        let dir = tempfile::tempdir().unwrap();
        let start = |path: &str, args: &[&str]| {
            let exe = dir.path().join(path);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::copy(r"C:\Windows\System32\ping.exe", &exe).unwrap();
            let mut command = Command::new(exe);
            command.args(["-n", "120", "127.0.0.1"]).args(args);
            command.stdout(Stdio::null()).spawn().unwrap()
        };
        let install_dir = dir.path().join("installed");
        let mut mine = [
            start(r"installed\RaphiiWinUtils.exe", &[]),
            start(r"installed\RaphiiWinUtilsTray.exe", &[]),
            start(r"installed\helpers\Watcher\Watcher.exe", &[]),
        ];
        let mut other = start(r"elsewhere\RaphiiWinUtils.exe", &[]);
        // cmd.exe keeps running with any arguments, which ping.exe does not.
        let node = |name: &str| {
            let exe = dir.path().join(name);
            fs::copy(r"C:\Windows\System32\cmd.exe", &exe).unwrap();
            Command::new(exe)
                .args(["/k", "rem"])
                .arg(install_dir.join(r"app\src\main.ts"))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let (mut service, mut editor) = (node("node.exe"), node("editor.exe"));

        powershell(&stop_script(&install_dir)).await.unwrap();
        for child in mine.iter_mut().chain([&mut service]) {
            assert!(child.try_wait().unwrap().is_some());
        }
        for child in [&mut other, &mut editor] {
            assert!(child.try_wait().unwrap().is_none());
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let release = dir.path().join("release");
        fs::create_dir(&release).unwrap();
        for exe in EXES {
            fs::write(release.join(exe), "new").unwrap();
        }
        replace_executables(&release, &install_dir).unwrap();
        assert_eq!(fs::read(install_dir.join(TRAY_EXE)).unwrap(), b"new");
        // With nothing left to stop it succeeds too.
        powershell(&stop_script(&install_dir)).await.unwrap();
    }

    #[tokio::test]
    async fn the_push_hook_keeps_other_hooks_and_is_not_added_twice() {
        let dir = tempfile::tempdir().unwrap();
        git(&["init"], dir.path()).await.unwrap();
        let hook = dir.path().join(".git/hooks/pre-push");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\necho mine\n").unwrap();
        let control = AppConfig::default().control;
        install_push_hook(&control, dir.path()).await.unwrap();
        let once = fs::read_to_string(&hook).unwrap();
        install_push_hook(&control, dir.path()).await.unwrap();
        assert_eq!(fs::read_to_string(&hook).unwrap(), once);
        assert!(
            once.starts_with("#!/bin/sh\necho mine\n\n# BEGIN"),
            "{once}"
        );
        let watcher = fs::read_to_string(dir.path().join(".git/hooks").join(HOOK_WATCHER)).unwrap();
        assert!(
            watcher.contains("-Uri 'http://127.0.0.1:17642/update/check'"),
            "{watcher}"
        );
    }

    #[tokio::test]
    async fn every_script_parses() {
        let dir = Path::new(DIR);
        for script in [
            stop_script(dir),
            shortcut_script(dir, "App"),
            logon_task_script(dir, "App"),
            vr_cleanup_task_script(),
            push_watcher_script("http://127.0.0.1:1/x"),
        ] {
            let check = format!(
                "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseInput({}, [ref]$null, [ref]$errors); if ($errors) {{ throw ($errors | Out-String) }}",
                ps(&script)
            );
            powershell(&check).await.unwrap();
        }
    }
}
