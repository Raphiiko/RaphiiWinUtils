use std::{ffi::OsStr, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IDLE_PRIORITY_CLASS: u32 = 0x40;

pub struct CommandResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a hidden command to completion. Kills it and fails when `timeout` passes.
pub async fn run<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<CommandResult> {
    run_with(program, args, cwd, timeout, CREATE_NO_WINDOW).await
}

async fn run_with<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
    flags: u32,
) -> Result<CommandResult> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(flags)
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .with_context(|| format!("Command timed out: {program}"))?
        .with_context(|| format!("Could not start {program}"))?;
    Ok(CommandResult {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Like [`run`], but a non-zero exit code is an error that carries the output.
pub async fn run_ok<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<CommandResult> {
    succeeded(program, run(program, args, cwd, timeout).await?)
}

/// Like [`run_ok`], but the command and what it starts only get processor time nobody else wants.
pub async fn run_idle<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<CommandResult> {
    let flags = CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS;
    succeeded(program, run_with(program, args, cwd, timeout, flags).await?)
}

fn succeeded(program: &str, result: CommandResult) -> Result<CommandResult> {
    if result.code != Some(0) {
        bail!(
            "{program} failed with code {:?}\n{}\n{}",
            result.code,
            result.stdout.trim(),
            result.stderr.trim()
        );
    }
    Ok(result)
}

/// Starts a program that outlives this one, without waiting for it. It gets a hidden console, because
/// PowerShell exits at once without one.
pub fn launch_detached<S: AsRef<OsStr>>(program: &str, args: &[S]) -> Result<()> {
    std::os::windows::process::CommandExt::creation_flags(
        &mut std::process::Command::new(program),
        CREATE_NO_WINDOW,
    )
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .with_context(|| format!("Could not start {program}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn reports_output_and_exit_codes() {
        let result = run("cmd.exe", &["/c", "echo hi& exit 3"], None, LIMIT)
            .await
            .unwrap();
        assert_eq!((result.stdout.trim(), result.code), ("hi", Some(3)));
        assert!(
            run_ok("cmd.exe", &["/c", "exit 3"], None, LIMIT)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_idle_command_passes_its_priority_on() {
        let script = "powershell -NoProfile (Get-Process -Id $PID).PriorityClass";
        let result = run_idle("cmd.exe", &["/c", script], None, LIMIT).await;
        assert_eq!(result.unwrap().stdout.trim(), "Idle");
    }

    #[tokio::test]
    async fn times_out() {
        let slow = run(
            "ping.exe",
            &["-n", "20", "127.0.0.1"],
            None,
            Duration::from_millis(100),
        );
        assert!(slow.await.is_err());
    }
}
