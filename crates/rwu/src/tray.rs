//! Keeps the tray program running beside the service.

use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    task::JoinHandle,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
};

use crate::{config::ControlConfig, install::TRAY_EXE, logger::Logger, process::CREATE_NO_WINDOW};

const RESTART_DELAY: Duration = Duration::from_secs(1);
/// The tray exits with this code when the user chose Exit in its menu.
const QUIT_CODE: i32 = 42;

pub type OnQuit = Arc<dyn Fn() + Send + Sync>;

/// Dropping it stops the tray program.
pub struct TraySupervisor(Option<JoinHandle<()>>);

impl TraySupervisor {
    pub fn start(config: ControlConfig, on_quit: OnQuit, log: &Logger) -> Self {
        let log = log.child("tray");
        if !config.enabled {
            return Self(None);
        }
        let exe = std::env::current_exe()
            .unwrap_or_default()
            .with_file_name(TRAY_EXE);
        if !exe.is_file() {
            log.warn("Tray program is missing", json!({"executable": exe}));
            return Self(None);
        }
        let args = vec![
            format!("http://{}:{}", config.host, config.port),
            config.taskbar_bluetooth_device,
            config.dji_mic_command,
        ];
        Self::supervise(exe, args, on_quit, log)
    }

    fn supervise(exe: PathBuf, args: Vec<String>, on_quit: OnQuit, log: Logger) -> Self {
        Self(Some(tokio::spawn(async move {
            loop {
                match run(&exe, &args, &log).await {
                    Ok(Some(QUIT_CODE)) => return on_quit(),
                    Ok(Some(0)) => {}
                    Ok(code) => log.warn("Tray program exited", json!({"code": code})),
                    Err(error) => log.warn(
                        "Tray program failed to run",
                        json!({"error": format!("{error:#}")}),
                    ),
                }
                tokio::time::sleep(RESTART_DELAY).await;
            }
        })))
    }
}

impl Drop for TraySupervisor {
    fn drop(&mut self) {
        // Ends `run`, whose job then closes and takes the tray program with it.
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

async fn run(exe: &PathBuf, args: &[String], log: &Logger) -> Result<Option<i32>> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .spawn()?;
    let _job =
        kill_on_close_job(&child).context("Could not tie the tray program to the service")?;
    let stderr = child
        .stderr
        .take()
        .context("The tray program has no stderr")?;
    // Its own task, because a program the tray started can hold stderr open after the tray exits.
    let log = log.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            log.warn("Tray diagnostic", json!({"message": line.trim()}));
        }
    });
    Ok(child.wait().await?.code())
}

/// Windows ends every process in the job when the returned handle closes, which also happens when
/// this process dies.
fn kill_on_close_job(child: &Child) -> Result<OwnedHandle> {
    let process = child
        .raw_handle()
        .context("The tray program already ended")?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None)?.0);
        let handle = HANDLE(job.as_raw_handle());
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )?;
        AssignProcessToJobObject(handle, HANDLE(process))?;
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Mutex};

    use super::*;

    fn powershell(script: String) -> (PathBuf, Vec<String>) {
        let exe = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into();
        (exe, vec!["-NoProfile".into(), "-Command".into(), script])
    }

    async fn wait_for(path: &Path) -> String {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.trim().is_empty()
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{} never appeared", path.display());
    }

    #[tokio::test]
    async fn restarts_after_a_crash_and_reports_quit() {
        let dir = tempfile::tempdir().unwrap();
        let log = Logger::new(dir.path().join("logs"), "test");
        let runs = dir.path().join("runs");
        let (exe, args) = powershell(format!(
            "Add-Content '{0}' run; [Console]::Error.WriteLine('oops'); if (@(Get-Content '{0}').Count -lt 2) {{ exit 3 }}; exit 42",
            runs.display()
        ));
        let (quit, quitted) = tokio::sync::oneshot::channel();
        let quit = Mutex::new(Some(quit));
        let on_quit = Arc::new(move || {
            let _ = quit.lock().unwrap().take().expect("quit once").send(());
        });
        let _tray = TraySupervisor::supervise(exe, args, on_quit, log);
        tokio::time::timeout(Duration::from_secs(30), quitted)
            .await
            .unwrap()
            .unwrap();
        let count = std::fs::read_to_string(runs).unwrap().lines().count();
        assert_eq!(count, 2);
        let logged = std::fs::read_dir(dir.path().join("logs"))
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<String>();
        assert!(logged.contains(r#""message":"oops""#), "{logged}");
        assert!(logged.contains(r#""code":3"#), "{logged}");
    }

    #[tokio::test]
    async fn dropping_it_ends_the_tray_and_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let (exe, args) = powershell(format!(
            "$ping = Start-Process ping.exe '-n 60 127.0.0.1' -NoNewWindow -PassThru; Set-Content '{}' \"$PID $($ping.Id)\"; Start-Sleep 60",
            pids.display()
        ));
        let tray = TraySupervisor::supervise(exe, args, Arc::new(|| {}), Logger::stderr());
        let pids = wait_for(&pids).await;
        let pids = pids.trim().replace(' ', ",");
        let count = || async {
            let script = format!("@(Get-Process -Id {pids} -ErrorAction SilentlyContinue).Count");
            let args = ["-NoProfile", "-Command", &script];
            let limit = Duration::from_secs(30);
            let found = crate::process::run("powershell.exe", &args, None, limit).await;
            found.unwrap().stdout.trim().to_owned()
        };
        assert_eq!(count().await, "2");
        drop(tray);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count().await, "0");
    }
}
