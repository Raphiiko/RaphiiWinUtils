use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use regex::Regex;

use super::VrDeps;
use crate::{
    config::AppConfig,
    matrix, process,
    types::{ProcessControl, VrStatus, write_atomic},
};

/// The recovery's real surroundings: Steam, Windows, Matrix, the VRChat logs and the journal.
pub struct SystemVrDeps {
    config: AppConfig,
    journal: PathBuf,
    vrchat_logs: PathBuf,
    processes: Arc<dyn ProcessControl>,
}

impl SystemVrDeps {
    pub fn new(config: &AppConfig, data_dir: PathBuf, processes: Arc<dyn ProcessControl>) -> Self {
        let home = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default());
        Self {
            config: config.clone(),
            journal: data_dir.join("hard-recovery-status.json"),
            vrchat_logs: home.join("AppData/LocalLow/VRChat/VRChat"),
            processes,
        }
    }
}

#[async_trait]
impl VrDeps for SystemVrDeps {
    async fn find_last_instance(&self) -> Result<Option<String>> {
        last_instance(self.vrchat_logs.clone(), SystemTime::UNIX_EPOCH).await
    }

    async fn has_joined_since(&self, instance_id: &str, since: SystemTime) -> Result<bool> {
        let joined = last_instance(self.vrchat_logs.clone(), since).await?;
        Ok(joined.as_deref() == Some(instance_id))
    }

    async fn running(&self, names: &[&str]) -> Result<BTreeSet<String>> {
        self.processes.running(names)
    }

    async fn stop(&self, names: &[&str]) -> Result<()> {
        self.processes.stop(names).await
    }

    async fn launch_steam_client(&self) -> Result<()> {
        process::launch_detached::<&str>(&self.config.vr_chat_recovery.steam_path, &[])
    }

    async fn launch_steam_app(&self, app_id: &str, args: &[String]) -> Result<()> {
        let mut command = vec!["-applaunch", app_id];
        command.extend(args.iter().map(String::as_str));
        let steam = &self.config.vr_chat_recovery.steam_path;
        process::run_ok(steam, &command, None, Duration::from_secs(15)).await?;
        Ok(())
    }

    async fn is_matrix_ready(&self) -> bool {
        matrix::is_ready(
            &self.config.matrix,
            &self.config.audio_modes.main_output_slot,
        )
        .await
    }

    async fn request_reboot(&self) -> Result<()> {
        let args = [
            "/r",
            "/f",
            "/t",
            "0",
            "/c",
            "RaphiiWinUtils SteamVR hard recovery",
        ];
        process::run_ok("shutdown.exe", &args, None, Duration::from_secs(10))
            .await
            .context("Forced reboot request failed")?;
        Ok(())
    }

    async fn load_status(&self) -> Result<Option<VrStatus>> {
        match std::fs::read_to_string(&self.journal) {
            Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn save_status(&self, status: VrStatus) -> Result<()> {
        if let Some(dir) = self.journal.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_atomic(
            &self.journal,
            format!("{}\n", serde_json::to_string(&status)?),
        )
    }

    async fn boot_marker(&self) -> Result<String> {
        Ok(boot_id().to_string())
    }
}

/// `KUSER_SHARED_DATA.BootId`, which Windows counts up on every boot.
fn boot_id() -> u32 {
    // The page is mapped read-only at this address in every process. The registry value
    // `PrefetchParameters\BootId` is no substitute: it lags behind on this PC.
    const BOOT_ID: *const u32 = (0x7FFE_0000_usize + 0x2C4) as *const u32;
    unsafe { BOOT_ID.read_volatile() }
}

/// The world instance VRChat joined last according to its newest log, unless that log was last
/// written before `since`.
async fn last_instance(log_dir: PathBuf, since: SystemTime) -> Result<Option<String>> {
    tokio::task::spawn_blocking(move || {
        let Some((modified, path)) = newest_log(&log_dir)? else {
            return Ok(None);
        };
        if modified < since {
            return Ok(None);
        }
        let log = std::fs::read(path)?;
        Ok(last_instance_in(&String::from_utf8_lossy(&log)))
    })
    .await?
}

fn newest_log(dir: &Path) -> Result<Option<(SystemTime, PathBuf)>> {
    let mut newest = None;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("output_log_") && name.ends_with(".txt") {
            // Not `entry.metadata()`: the directory's copy of the time is stale while VRChat
            // holds the log open.
            let modified = std::fs::metadata(entry.path())?.modified()?;
            newest = newest.max(Some((modified, entry.path())));
        }
    }
    Ok(newest)
}

fn last_instance_in(log: &str) -> Option<String> {
    static JOIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)\[Behaviour\]\s+Joining(?:\s+or\s+Creating\s+Room:)?\s+(wrld_[0-9a-f-]+:[^\s"']+)"#,
        )
        .expect("valid pattern")
    });
    Some(JOIN.captures_iter(log).last()?[1].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{types::VrPhase, win::processes::Processes};

    fn deps(dir: &Path) -> SystemVrDeps {
        let mut deps =
            SystemVrDeps::new(&AppConfig::default(), dir.join("data"), Arc::new(Processes));
        deps.vrchat_logs = dir.into();
        deps
    }

    #[tokio::test]
    async fn uses_the_last_joined_instance_from_the_newest_log() {
        let dir = tempfile::tempdir().unwrap();
        let deps = deps(dir.path());
        assert_eq!(deps.find_last_instance().await.unwrap(), None);

        let now = SystemTime::now();
        let write = |name: &str, age: u64, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(now - Duration::from_secs(age)).unwrap();
        };
        write(
            "output_log_a.txt",
            60,
            "[Behaviour] Joining wrld_11111111-1111-1111-1111-111111111111:old~region(us)\n\
             [Behaviour] Joining or Creating Room: \
             wrld_22222222-2222-2222-2222-222222222222:new~region(eu)\n",
        );
        write(
            "output_log_b.txt",
            90,
            "[Behaviour] Joining wrld_3:older~region(eu)",
        );
        write("other.txt", 0, "[Behaviour] Joining wrld_4:other");

        let expected = "wrld_22222222-2222-2222-2222-222222222222:new~region(eu)";
        assert_eq!(
            deps.find_last_instance().await.unwrap().as_deref(),
            Some(expected)
        );
        let since = |age| now - Duration::from_secs(age);
        assert!(deps.has_joined_since(expected, since(70)).await.unwrap());
        assert!(!deps.has_joined_since(expected, since(50)).await.unwrap());
        assert!(!deps.has_joined_since("wrld_3:x", since(70)).await.unwrap());
    }

    #[tokio::test]
    async fn journal_round_trips_and_a_damaged_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let deps = deps(dir.path());
        assert_eq!(deps.load_status().await.unwrap(), None);
        let status = VrStatus {
            phase: VrPhase::RebootCommanded,
            boot_marker: Some("7".into()),
            ..Default::default()
        };
        deps.save_status(status.clone()).await.unwrap();
        assert_eq!(deps.load_status().await.unwrap(), Some(status));
        std::fs::write(&deps.journal, "{").unwrap();
        assert!(deps.load_status().await.is_err());
    }

    #[test]
    fn boot_id_is_set_and_stable() {
        assert_ne!(boot_id(), 0);
        assert_eq!(boot_id(), boot_id());
    }
}
