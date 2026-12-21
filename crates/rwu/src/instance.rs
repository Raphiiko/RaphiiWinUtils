//! One service per user session, and the user's choice to keep it closed until the next boot.

use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
    System::{SystemInformation::GetTickCount64, Threading::CreateMutexW},
};
use windows::core::HSTRING;

/// Held for the life of the process. Windows releases it when the process dies, however it dies.
pub struct InstanceLock(HANDLE);

/// `None` when another process holds `name`.
pub fn acquire(name: &str) -> Result<Option<InstanceLock>> {
    let handle = unsafe { CreateMutexW(None, false, &HSTRING::from(format!("Local\\{name}")))? };
    let lock = InstanceLock(handle);
    let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok((!taken).then_some(lock))
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn record_manual_exit(data_dir: &Path) -> Result<()> {
    std::fs::write(
        data_dir.join("manual-exit.json"),
        millis(SystemTime::now()).to_string(),
    )?;
    Ok(())
}

/// Whether an automatic start should stop because the user chose Exit since the last boot. A
/// manual start clears that choice.
pub fn should_stay_exited(data_dir: &Path, manual: bool) -> bool {
    let uptime = Duration::from_millis(unsafe { GetTickCount64() });
    stay_exited(data_dir, manual, millis(SystemTime::now() - uptime))
}

fn stay_exited(data_dir: &Path, manual: bool, boot_ms: u128) -> bool {
    let path = data_dir.join("manual-exit.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    if !manual
        && text
            .trim()
            .parse::<u128>()
            .is_ok_and(|exited| exited > boot_ms)
    {
        return true;
    }
    let _ = std::fs::remove_file(path);
    false
}

fn millis(at: SystemTime) -> u128 {
    at.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_is_refused_until_the_first_ends() {
        let name = format!("rwu-test-{}", uuid::Uuid::new_v4());
        let first = acquire(&name).unwrap();
        assert!(first.is_some());
        assert!(acquire(&name).unwrap().is_none());
        drop(first);
        assert!(acquire(&name).unwrap().is_some());
    }

    #[test]
    fn a_manual_exit_lasts_until_reboot_or_a_manual_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manual-exit.json");
        assert!(!stay_exited(dir.path(), false, 100));
        std::fs::write(&path, "200").unwrap();
        assert!(stay_exited(dir.path(), false, 100));
        assert!(!stay_exited(dir.path(), true, 100));
        assert!(!path.exists());
        std::fs::write(&path, "200").unwrap();
        assert!(!stay_exited(dir.path(), false, 300));
        assert!(!path.exists());
    }
}
