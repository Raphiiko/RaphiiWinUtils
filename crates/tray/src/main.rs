//! The taskbar strip and the popup it opens:
//! `RaphiiWinUtilsTray.exe <service url> <bluetooth device name> <djimic command>`.
//! Exit code 42 means the user chose Exit; any other end is a crash, after
//! which the service starts the process again.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod popup;
mod render;
mod status;
mod strip;

use std::sync::mpsc;

use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, TranslateMessage,
};

/// Prints NSH's log and ends the process when NSH reports that the app
/// cannot go on: it has no other signal for that after the app's start.
struct Log;

impl log::Log for Log {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        eprintln!("{} {}: {message}", record.level(), record.target());
        let fatal = ["stopped: ", "bundle failed: ", "failed to start JS: "];
        if record.level() == log::Level::Error && fatal.iter().any(|what| message.starts_with(what))
        {
            std::process::exit(1);
        }
    }

    fn flush(&self) {}
}

/// Runs the calling thread's message loop until `WM_QUIT`.
fn run_messages() {
    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn main() {
    // A panic on any thread would leave half of the process running.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::exit(1);
    }));
    log::set_logger(&Log).unwrap();
    log::set_max_level(log::LevelFilter::Warn);

    let mut args = std::env::args().skip(1);
    let base = args
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:17642".into());
    let bluetooth = args.next().unwrap_or_default();
    let djimic = args.next().unwrap_or_default();

    let (refresh, refreshes) = mpsc::channel();
    let popup = popup::create(&base, None, move || {
        let _ = refresh.send(());
    });
    strip::start(
        popup,
        status::Sources {
            base,
            bluetooth,
            djimic,
            refreshes,
        },
    );
    run_messages();
    std::process::exit(1);
}
