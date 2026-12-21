use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::{
    logger::Logger,
    types::{ProcessControl, QwenPermission},
};

const POLL: Duration = Duration::from_secs(2);
const VR_PROCESSES: [&str; 5] = [
    "VRChat",
    "vrserver",
    "vrmonitor",
    "vrcompositor",
    "vrstartup",
];

/// Keeps the local Qwen model off the GPU while VRChat or SteamVR runs. llama-swap's model start
/// script asks `load_permission` before every load and refuses without an explicit yes, so Qwen
/// also cannot load while this service is down. The poll stops a model that was loaded before VR
/// started, or that was started without the script.
pub struct QwenGuard {
    processes: Arc<dyn ProcessControl>,
    runtime_dir: PathBuf,
    log: Logger,
}

impl QwenGuard {
    /// `runtime_dir` holds the llama.cpp executables that run the model.
    pub fn new(
        processes: Arc<dyn ProcessControl>,
        runtime_dir: PathBuf,
        log: &Logger,
    ) -> Arc<Self> {
        Arc::new(Self {
            processes,
            runtime_dir,
            log: log.child("qwen-guard"),
        })
    }

    /// Polls until the returned task is aborted.
    pub fn start(self: &Arc<Self>) -> JoinHandle<()> {
        let guard = self.clone();
        tokio::spawn(async move {
            let mut failing = false;
            loop {
                let result = guard.enforce();
                if let Err(error) = &result
                    && !failing
                {
                    guard.log.warn(
                        "Qwen guard check failed",
                        json!({"error": format!("{error:#}")}),
                    );
                }
                failing = result.is_err();
                tokio::time::sleep(POLL).await;
            }
        })
    }

    fn running_vr(&self) -> Result<Vec<&'static str>> {
        let running = self.processes.running(&VR_PROCESSES)?;
        Ok(VR_PROCESSES
            .into_iter()
            .filter(|name| running.contains(&name.to_lowercase()))
            .collect())
    }

    fn enforce(&self) -> Result<()> {
        let vr = self.running_vr()?;
        if vr.is_empty() {
            return Ok(());
        }
        for id in self.processes.ids_under(&self.runtime_dir)? {
            match self.processes.kill(id) {
                Ok(()) => self.log.info(
                    "Unloaded Qwen because VR is running",
                    json!({"processId": id, "vr": vr}),
                ),
                Err(error) => self.log.warn(
                    "Could not stop a Qwen process",
                    json!({"processId": id, "error": format!("{error:#}")}),
                ),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl QwenPermission for QwenGuard {
    async fn load_permission(&self) -> Value {
        match self.running_vr() {
            Ok(vr) if vr.is_empty() => {
                json!({"allowed": true, "reason": "VRChat and SteamVR are not running"})
            }
            Ok(vr) => {
                json!({"allowed": false, "reason": format!("VR is running ({})", vr.join(", "))})
            }
            Err(error) => {
                self.log.warn(
                    "Qwen load refused because the process check failed",
                    json!({"error": format!("{error:#}")}),
                );
                json!({
                    "allowed": false,
                    "reason": "RaphiiWinUtils could not check whether VR is running"
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::Path, sync::Mutex};

    use anyhow::anyhow;

    use super::*;

    struct Fake {
        /// `None` makes the query fail.
        vr: Option<&'static str>,
        killed: Mutex<Vec<u32>>,
    }

    #[async_trait]
    impl ProcessControl for Fake {
        fn running(&self, _names: &[&str]) -> Result<BTreeSet<String>> {
            let vr = self.vr.ok_or_else(|| anyhow!("query failed"))?;
            Ok(vr.split_whitespace().map(str::to_owned).collect())
        }
        fn ids_under(&self, dir: &Path) -> Result<Vec<u32>> {
            assert_eq!(dir, Path::new("qwen"));
            Ok(vec![11, 12])
        }
        fn kill(&self, id: u32) -> Result<()> {
            self.killed.lock().unwrap().push(id);
            // One process that cannot be stopped must not protect the next.
            Err(anyhow!("access denied"))
        }
        async fn stop(&self, _names: &[&str]) -> Result<()> {
            unreachable!()
        }
    }

    /// The load permission, and the processes killed by the first poll.
    async fn check(vr: Option<&'static str>) -> (Value, Vec<u32>) {
        let fake = Arc::new(Fake {
            vr,
            killed: Mutex::default(),
        });
        let guard = QwenGuard::new(fake.clone(), "qwen".into(), &Logger::stderr());
        let permission = guard.load_permission().await;
        let poll = guard.start();
        tokio::time::sleep(POLL / 2).await;
        poll.abort();
        let killed = fake.killed.lock().unwrap().clone();
        (permission, killed)
    }

    #[tokio::test(start_paused = true)]
    async fn refuses_a_load_and_stops_qwen_while_vr_runs() {
        for name in ["vrchat", "vrserver", "vrmonitor"] {
            let (permission, killed) = check(Some(name)).await;
            assert_eq!(permission["allowed"], false);
            assert_eq!(killed, [11, 12]);
        }
        let (permission, _) = check(Some("vrchat vrserver")).await;
        assert_eq!(permission["reason"], "VR is running (VRChat, vrserver)");
    }

    #[tokio::test(start_paused = true)]
    async fn allows_a_load_and_leaves_qwen_alone_without_vr() {
        let (permission, killed) = check(Some("")).await;
        assert_eq!(permission["allowed"], true);
        assert!(killed.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn refuses_a_load_when_the_process_check_fails() {
        let (permission, killed) = check(None).await;
        assert_eq!(permission["allowed"], false);
        assert!(killed.is_empty());
    }
}
