//! Shows the doorbell in VR: runs the overlay program while SteamVR runs and tells it who is at
//! the door.

use std::{path::PathBuf, process::Stdio, str::FromStr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    process::ChildStdin,
    sync::mpsc::UnboundedReceiver,
    task::JoinHandle,
    time::{Instant, sleep_until},
};

use crate::{
    config::DoorbellConfig, logger::Logger, process::spawn_companion, types::ProcessControl,
};

const STEAMVR: &str = "vrserver";
const POLL: Duration = Duration::from_secs(2);
const RESTART_DELAY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Doorbell {
    Ring,
    Person,
    /// Nobody is at the door any more.
    Hide,
}

impl Doorbell {
    fn line(self) -> &'static str {
        match self {
            Self::Ring => "ring\n",
            Self::Person => "person\n",
            Self::Hide => "hide\n",
        }
    }
}

impl FromStr for Doorbell {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(match text {
            "ring" => Self::Ring,
            "person" => Self::Person,
            "hide" => Self::Hide,
            _ => bail!("Unknown doorbell command"),
        })
    }
}

/// Dropping it stops the overlay program.
pub struct DoorbellOverlay(JoinHandle<()>);

impl DoorbellOverlay {
    /// Commands that arrive while SteamVR does not run are dropped.
    pub fn start(
        exe: PathBuf,
        config: DoorbellConfig,
        files_dir: PathBuf,
        processes: Arc<dyn ProcessControl>,
        commands: UnboundedReceiver<Doorbell>,
        log: &Logger,
    ) -> Self {
        let args = vec![
            files_dir.to_string_lossy().into_owned(),
            config.go2rtc_address,
            config.quick_stream,
            config.sharp_stream,
        ];
        let supervisor = Supervisor {
            exe,
            args,
            processes,
            commands,
            log: log.child("doorbell"),
            poll: POLL,
            restart_delay: RESTART_DELAY,
        };
        Self(tokio::spawn(supervisor.run(config.enabled)))
    }
}

impl Drop for DoorbellOverlay {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Supervisor {
    exe: PathBuf,
    args: Vec<String>,
    processes: Arc<dyn ProcessControl>,
    commands: UnboundedReceiver<Doorbell>,
    log: Logger,
    poll: Duration,
    restart_delay: Duration,
}

impl Supervisor {
    async fn run(mut self, enabled: bool) {
        if !enabled {
            return;
        }
        if !self.exe.is_file() {
            self.log.warn(
                "Overlay program is missing",
                json!({"executable": self.exe}),
            );
            return;
        }
        loop {
            self.wait_until_steamvr(true).await;
            match self.show().await {
                Ok(()) => self.wait_until_steamvr(false).await,
                Err(error) => {
                    self.log.warn(
                        "Overlay program stopped",
                        json!({"error": format!("{error:#}")}),
                    );
                    self.idle(self.restart_delay).await;
                }
            }
        }
    }

    /// Runs the overlay until SteamVR is gone.
    async fn show(&mut self) -> Result<()> {
        let (mut child, _job) = spawn_companion(
            &self.exe,
            &self.args,
            Stdio::piped(),
            "Overlay diagnostic",
            &self.log,
        )?;
        let mut stdin = child.stdin.take().context("The overlay has no stdin")?;
        self.log.info("SteamVR runs, overlay started", Value::Null);
        loop {
            tokio::select! {
                status = child.wait() => {
                    let status = status?;
                    if status.success() {
                        return Ok(());
                    }
                    bail!("The overlay program exited with {status}");
                }
                Some(command) = self.commands.recv() => {
                    self.log.info("Doorbell", json!({"command": format!("{command:?}")}));
                    send(&mut stdin, command).await?;
                }
                () = tokio::time::sleep(self.poll) => {
                    if !self.steamvr_runs() {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// An unanswered question counts as running, so a failed check never stops a working overlay.
    fn steamvr_runs(&self) -> bool {
        self.processes
            .running(&[STEAMVR])
            .map_or(true, |running| !running.is_empty())
    }

    async fn wait_until_steamvr(&mut self, runs: bool) {
        while self.steamvr_runs() != runs {
            self.idle(self.poll).await;
        }
    }

    /// Waits and drops the commands that come in, so an old visit never shows up later.
    async fn idle(&mut self, time: Duration) {
        let end = Instant::now() + time;
        loop {
            tokio::select! {
                () = sleep_until(end) => return,
                Some(_) = self.commands.recv() => {}
            }
        }
    }
}

async fn send(stdin: &mut ChildStdin, command: Doorbell) -> Result<()> {
    stdin.write_all(command.line().as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        path::Path,
        sync::atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::mqtt::tests::until;

    #[derive(Default)]
    struct SteamVr(AtomicBool);

    #[async_trait]
    impl ProcessControl for SteamVr {
        fn running(&self, names: &[&str]) -> Result<BTreeSet<String>> {
            assert_eq!(names, [STEAMVR]);
            Ok(self
                .0
                .load(Ordering::SeqCst)
                .then(|| STEAMVR.to_owned())
                .into_iter()
                .collect())
        }
        fn ids_under(&self, _: &Path) -> Result<Vec<u32>> {
            unreachable!()
        }
        fn kill(&self, _: u32) -> Result<()> {
            unreachable!()
        }
        async fn stop(&self, _: &[&str]) -> Result<()> {
            unreachable!()
        }
    }

    /// The overlay is a script that writes down when it starts and what it hears.
    #[tokio::test]
    async fn runs_with_steamvr_and_passes_visits_on() {
        let dir = tempfile::tempdir().unwrap();
        let heard = dir.path().join("heard");
        let script = format!(
            "Add-Content '{0}' start; while ($line = [Console]::In.ReadLine()) {{ Add-Content '{0}' $line }}",
            heard.display()
        );
        let read = || {
            std::fs::read_to_string(&heard)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let steamvr = Arc::new(SteamVr::default());
        let (visits, commands) = mpsc::unbounded_channel();
        let supervisor = Supervisor {
            exe: r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into(),
            args: vec!["-NoProfile".into(), "-Command".into(), script],
            processes: steamvr.clone(),
            commands,
            log: Logger::stderr(),
            poll: Duration::from_millis(50),
            restart_delay: Duration::from_millis(50),
        };
        let overlay = DoorbellOverlay(tokio::spawn(supervisor.run(true)));

        visits.send(Doorbell::Ring).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(read().is_empty(), "nothing runs without SteamVR");

        steamvr.0.store(true, Ordering::SeqCst);
        until("the start", || read() == ["start"]).await;
        visits.send(Doorbell::Person).unwrap();
        visits.send(Doorbell::Hide).unwrap();
        until("the visit", || read() == ["start", "person", "hide"]).await;

        steamvr.0.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        visits.send(Doorbell::Ring).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        steamvr.0.store(true, Ordering::SeqCst);
        until("the next start", || {
            read() == ["start", "person", "hide", "start"]
        })
        .await;
        drop(overlay);
    }
}
