#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{process::ExitCode, time::Duration};

use anyhow::{Result, bail};
use rwu::{
    config, install, instance,
    logger::Logger,
    service::{Service, System},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Every part gets this long in total to stop before the process ends anyway.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    let data_dir = config::data_dir();
    let log = Logger::new(data_dir.join("logs"), "raphii-win-utils");
    // A half-dead service is worse than none: the logon task starts a new one within a minute.
    let panic_log = log.clone();
    std::panic::set_hook(Box::new(move |info| {
        panic_log.error("Panic", json!({"error": info.to_string()}));
        std::process::exit(1);
    }));
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(_) => return ExitCode::FAILURE,
    };
    let result = runtime.block_on(run(&log));
    // Blocking calls that hang in a driver must not keep the process alive.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log.error("Fatal failure", json!({"error": format!("{error:#}")}));
            ExitCode::FAILURE
        }
    }
}

async fn run(log: &Logger) -> Result<()> {
    let data_dir = config::data_dir();
    let mut args = std::env::args().skip(1);
    let command = args.next();
    let manual = match command.as_deref() {
        Some("install") => return install::install(&config::load(&data_dir)?, log).await,
        Some("--manual") => true,
        None => false,
        Some(other) => bail!("Unknown argument: {other}"),
    };
    if instance::should_stay_exited(&data_dir, manual) {
        return Ok(());
    }
    // The logon task starts the service every minute, so a running instance is the normal case.
    let Some(_lock) = instance::acquire("RaphiiWinUtils")? else {
        return Ok(());
    };

    let config = config::load(&data_dir)?;
    let quit = CancellationToken::new();
    let system = System::real(&config, log);
    let service = Service::start(config, data_dir, system, quit.clone(), log).await?;
    tokio::select! {
        () = quit.cancelled() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    if tokio::time::timeout(STOP_TIMEOUT, service.stop())
        .await
        .is_err()
    {
        log.warn("The service did not stop in time", json!({}));
    }
    Ok(())
}
