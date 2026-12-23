//! Keeps the tray program running beside the service.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use serde_json::json;
use tokio::task::JoinHandle;

use crate::{config::ControlConfig, logger::Logger, process::spawn_companion};

const RESTART_DELAY: Duration = Duration::from_secs(1);
/// The tray exits with this code when the user chose Exit in its menu.
const QUIT_CODE: i32 = 42;

pub type OnQuit = Arc<dyn Fn() + Send + Sync>;

/// Dropping it stops the tray program.
pub struct TraySupervisor(Option<JoinHandle<()>>);

impl TraySupervisor {
    pub fn start(exe: PathBuf, config: ControlConfig, on_quit: OnQuit, log: &Logger) -> Self {
        let log = log.child("tray");
        if !config.enabled {
            return Self(None);
        }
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

async fn run(exe: &Path, args: &[String], log: &Logger) -> Result<Option<i32>> {
    let (mut child, _job) = spawn_companion(exe, args, Stdio::null(), "Tray diagnostic", log)?;
    Ok(child.wait().await?.code())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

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
        let ended = async { while count().await != "0" {} };
        tokio::time::timeout(Duration::from_secs(10), ended)
            .await
            .expect("both processes end");
    }
}
