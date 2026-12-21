use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::time::Instant;
use windows::{
    Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
            },
        },
    },
    core::{Owned, PWSTR},
};

use crate::{process, types::ProcessControl};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Processes;

#[async_trait]
impl ProcessControl for Processes {
    fn running(&self, names: &[&str]) -> Result<BTreeSet<String>> {
        Ok(matching(names)?.into_values().collect())
    }

    /// Skips processes whose path Windows does not reveal, such as protected ones.
    fn ids_under(&self, dir: &Path) -> Result<Vec<u32>> {
        let dir = dir.to_string_lossy().to_lowercase();
        Ok(snapshot()?
            .into_keys()
            .filter(|&id| {
                image_path(id).is_ok_and(|path| Path::new(&path.to_lowercase()).starts_with(&dir))
            })
            .collect())
    }

    fn kill(&self, id: u32) -> Result<()> {
        unsafe {
            let process = Owned::new(OpenProcess(PROCESS_TERMINATE, false, id)?);
            TerminateProcess(*process, 1)?;
        }
        Ok(())
    }

    /// Only the process ids that run when the call starts count: one that a supervisor starts
    /// again under the same name is not a failed stop.
    async fn stop(&self, names: &[&str]) -> Result<()> {
        let targets = matching(names)?;
        if targets.is_empty() {
            return Ok(());
        }
        let mut args = vec!["/F".to_owned(), "/T".to_owned()];
        for id in targets.keys() {
            args.extend(["/PID".to_owned(), id.to_string()]);
        }
        // The exit check decides whether the stop worked, not taskkill's exit code.
        let _ = process::run("taskkill.exe", &args, None, COMMAND_TIMEOUT).await;
        if wait_for_exit(&targets, Duration::from_secs(5)).await? {
            return Ok(());
        }

        // SteamVR may run elevated, where only this scheduled task can stop it.
        if targets
            .values()
            .any(|name| name == "vrmonitor" || name == "vrserver")
        {
            let task = ["/Run", "/TN", "RaphiiWinUtils VR Cleanup"];
            let cleanup = process::run("schtasks.exe", &task, None, COMMAND_TIMEOUT).await;
            if cleanup.is_ok_and(|result| result.code == Some(0))
                && wait_for_exit(&targets, Duration::from_secs(30)).await?
            {
                return Ok(());
            }
        }

        let remaining: BTreeSet<String> = survivors(&targets)?.into_values().collect();
        if remaining.is_empty() {
            return Ok(());
        }
        let remaining: Vec<String> = remaining.into_iter().collect();
        bail!(
            "Windows process stop failed; still running: {}",
            remaining.join(", ")
        );
    }
}

async fn wait_for_exit(targets: &BTreeMap<u32, String>, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if survivors(targets)?.is_empty() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn survivors(targets: &BTreeMap<u32, String>) -> Result<BTreeMap<u32, String>> {
    let mut running = snapshot()?;
    running.retain(|id, name| targets.get(id) == Some(name));
    Ok(running)
}

fn matching(names: &[&str]) -> Result<BTreeMap<u32, String>> {
    let mut running = snapshot()?;
    running.retain(|_, running| names.iter().any(|name| name.to_lowercase() == *running));
    Ok(running)
}

/// Every process id with its lowercased name, without `.exe`. An incomplete listing is an error,
/// because callers read a missing name as "not running".
fn snapshot() -> Result<BTreeMap<u32, String>> {
    let mut processes = BTreeMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        let handle = Owned::new(
            CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
                .context("Windows process query failed")?,
        );
        let mut next = Process32FirstW(*handle, &mut entry);
        while next.is_ok() {
            let name = &entry.szExeFile;
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let name = String::from_utf16_lossy(&name[..end]).to_lowercase();
            let name = name.strip_suffix(".exe").unwrap_or(&name).to_owned();
            processes.insert(entry.th32ProcessID, name);
            next = Process32NextW(*handle, &mut entry);
        }
        if let Err(error) = next
            && error.code() != ERROR_NO_MORE_FILES.to_hresult()
        {
            return Err(error).context("Windows process query failed");
        }
    }
    Ok(processes)
}

fn image_path(id: u32) -> Result<String> {
    let mut buffer = [0u16; 32_768];
    let mut length = buffer.len() as u32;
    unsafe {
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id)?);
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )?;
    }
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISSING: &str = "RaphiiWinUtilsDefinitelyMissing";

    fn own_exe() -> std::path::PathBuf {
        std::env::current_exe().unwrap()
    }

    #[test]
    fn finds_present_names_in_any_case_and_leaves_out_absent_ones() {
        let own = own_exe();
        let own = own.file_stem().unwrap().to_str().unwrap();
        assert_eq!(
            Processes.running(&[&own.to_uppercase(), MISSING]).unwrap(),
            BTreeSet::from([own.to_lowercase()])
        );
        assert!(Processes.running(&[]).unwrap().is_empty());
    }

    #[test]
    fn finds_ids_by_executable_directory() {
        let own = own_exe();
        let dir = own.parent().unwrap();
        let ids = Processes.ids_under(dir).unwrap();
        assert!(ids.contains(&std::process::id()));
        // A sibling that only shares the start of its name is another directory.
        let prefix = dir.to_str().unwrap().strip_suffix("ps").unwrap().to_owned();
        assert!(Processes.ids_under(Path::new(&prefix)).unwrap().is_empty());
    }

    #[tokio::test]
    async fn stopping_an_absent_process_succeeds() {
        Processes.stop(&[MISSING]).await.unwrap();
    }

    /// A uniquely named copy of ping, so the stop by name cannot reach anyone else's process.
    #[tokio::test]
    async fn stops_and_kills_its_own_test_process() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("rwu-test-ping-{}", std::process::id());
        let exe = dir.path().join(format!("{name}.exe"));
        std::fs::copy(r"C:\Windows\System32\PING.EXE", &exe).unwrap();
        let start = || {
            std::process::Command::new(&exe)
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };

        let mut child = start();
        assert_eq!(Processes.running(&[&name]).unwrap().len(), 1);
        Processes.stop(&[&name]).await.unwrap();
        assert!(Processes.running(&[&name]).unwrap().is_empty());
        assert!(!child.wait().unwrap().success());

        let mut child = start();
        assert_eq!(Processes.ids_under(dir.path()).unwrap(), [child.id()]);
        Processes.kill(child.id()).unwrap();
        assert!(!child.wait().unwrap().success());
    }
}
