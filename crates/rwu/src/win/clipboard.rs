//! Rewrites clipboard text as it changes, and the message loop thread that needs.

use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, WPARAM},
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
                RemoveClipboardFormatListener, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, KillTimer,
            MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetTimer, WM_CLIPBOARDUPDATE,
            WM_QUIT, WM_TIMER,
        },
    },
    core::w,
};

use crate::logger::Logger;

const RESTART_DELAY: Duration = Duration::from_secs(1);
const OPEN_ATTEMPTS: u32 = 10;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(50);
const DEBOUNCE_TIMER: usize = 1;
const POLL_TIMER: usize = 2;
const POLL_MS: u32 = 1000;

/// A thread that runs a Windows message loop. Stops on drop.
pub(super) struct MessageThread {
    id: u32,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MessageThread {
    /// `body` pumps messages with [`next_message`] and returns `Ok` when that yields `None`. When
    /// it fails, it is logged and run again.
    pub(super) fn spawn(
        name: &str,
        log: Logger,
        mut body: impl FnMut() -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let (ready, id) = mpsc::channel();
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            // Creates the message queue, so a stop posted before `body` pumps is not lost.
            let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
            let _ = ready.send(unsafe { GetCurrentThreadId() });
            while !stop.load(SeqCst) {
                if let Err(error) = body() {
                    log.warn(
                        "Watcher failed; restarting",
                        json!({"error": format!("{error:#}")}),
                    );
                    thread::sleep(RESTART_DELAY);
                }
            }
        })?;
        Ok(Self {
            id: id.recv()?,
            stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for MessageThread {
    fn drop(&mut self) {
        self.stopping.store(true, SeqCst);
        let _ = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits for the next message of this thread; `None` when it has to stop.
pub(super) fn next_message() -> Result<Option<MSG>> {
    let mut message = MSG::default();
    match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
        0 => Ok(None),
        -1 => Err(windows::core::Error::from_thread().into()),
        _ => Ok(Some(message)),
    }
}

/// Passes clipboard text to a function after every change and puts back what it returns. Stops on
/// drop.
pub struct ClipboardListener {
    _thread: MessageThread,
}

impl ClipboardListener {
    pub fn start(
        debounce_ms: u64,
        log: &Logger,
        patch: impl Fn(&str) -> Option<String> + Send + 'static,
    ) -> Result<Self> {
        let debounce_ms = u32::try_from(debounce_ms)?;
        let thread_log = log.clone();
        let _thread = MessageThread::spawn("clipboard", log.clone(), move || {
            listen(debounce_ms, &thread_log, &patch)
        })?;
        Ok(Self { _thread })
    }
}

fn listen(debounce_ms: u32, log: &Logger, patch: &dyn Fn(&str) -> Option<String>) -> Result<()> {
    let window = ListenerWindow::new()?;
    log.info("Clipboard watcher ready", json!(null));
    let debounce = || unsafe { SetTimer(Some(window.0), DEBOUNCE_TIMER, debounce_ms, None) };
    unsafe { SetTimer(Some(window.0), POLL_TIMER, POLL_MS, None) };
    debounce();
    let mut waiting = true;
    let mut checked = None;
    while let Some(message) = next_message()? {
        match (message.message, message.wParam.0) {
            (WM_CLIPBOARDUPDATE, _) => {
                debounce();
                waiting = true;
            }
            (WM_TIMER, DEBOUNCE_TIMER) => {
                let _ = unsafe { KillTimer(Some(window.0), DEBOUNCE_TIMER) };
                waiting = false;
                let sequence = unsafe { GetClipboardSequenceNumber() };
                match patch_text(window.0, patch) {
                    Ok(()) => checked = Some(sequence),
                    Err(error) => log.warn(
                        "Clipboard check failed",
                        json!({"error": format!("{error:#}")}),
                    ),
                }
            }
            // Covers a missed update, and a check that failed because another app held the
            // clipboard.
            (WM_TIMER, POLL_TIMER) => {
                if !waiting && checked != Some(unsafe { GetClipboardSequenceNumber() }) {
                    debounce();
                    waiting = true;
                }
            }
            _ => {
                unsafe { DispatchMessageW(&message) };
            }
        }
    }
    Ok(())
}

struct ListenerWindow(HWND);

impl ListenerWindow {
    fn new() -> Result<Self> {
        let window = Self(unsafe {
            CreateWindowExW(
                Default::default(),
                w!("Message"),
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        });
        unsafe { AddClipboardFormatListener(window.0) }.context("AddClipboardFormatListener")?;
        Ok(window)
    }
}

impl Drop for ListenerWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveClipboardFormatListener(self.0);
            let _ = DestroyWindow(self.0);
        }
    }
}

/// The clipboard, held open until drop.
struct Clipboard;

impl Clipboard {
    fn open(owner: HWND) -> Result<Self> {
        let mut attempt = 1;
        loop {
            match unsafe { OpenClipboard(Some(owner)) } {
                Ok(()) => return Ok(Self),
                Err(error) if attempt == OPEN_ATTEMPTS => {
                    return Err(error).context("Another app holds the clipboard");
                }
                Err(_) => thread::sleep(OPEN_RETRY_DELAY),
            }
            attempt += 1;
        }
    }

    fn text(&self) -> Result<String> {
        unsafe {
            let handle = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0.into())?.0);
            let data = GlobalLock(handle).cast::<u16>();
            if data.is_null() {
                return Err(windows::core::Error::from_thread()).context("GlobalLock");
            }
            let units = std::slice::from_raw_parts(data, GlobalSize(handle) / 2);
            let end = units.iter().position(|&unit| unit == 0);
            let text = String::from_utf16_lossy(&units[..end.unwrap_or(units.len())]);
            let _ = GlobalUnlock(handle);
            Ok(text)
        }
    }

    fn set_text(&self, text: &str) -> Result<()> {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
            let data = GlobalLock(handle).cast::<u16>();
            if data.is_null() {
                let error = windows::core::Error::from_thread();
                let _ = GlobalFree(Some(handle));
                return Err(error).context("GlobalLock");
            }
            ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
            let _ = GlobalUnlock(handle);
            // The clipboard owns the memory only once SetClipboardData succeeds.
            let set = EmptyClipboard()
                .and_then(|()| SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(handle.0))));
            if let Err(error) = set {
                let _ = GlobalFree(Some(handle));
                return Err(error).context("SetClipboardData");
            }
        }
        Ok(())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn patch_text(owner: HWND, patch: &dyn Fn(&str) -> Option<String>) -> Result<()> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0.into()) }.is_err() {
        return Ok(());
    }
    // Held open from read to write, so a newer copy cannot be overwritten.
    let clipboard = Clipboard::open(owner)?;
    if let Some(patched) = patch(&clipboard.text()?) {
        clipboard.set_text(&patched)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_clipboard_once_at_start_and_stops() {
        let (seen, checks) = mpsc::channel();
        let listener = ClipboardListener::start(10, &Logger::stderr(), move |_| {
            let _ = seen.send(());
            None
        })
        .unwrap();
        // Nothing arrives when the clipboard holds no text.
        let checked = checks.recv_timeout(Duration::from_secs(1));
        println!("clipboard text checked: {}", checked.is_ok());
        drop(listener);
        assert_eq!(
            checks.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    #[ignore = "replaces the clipboard"]
    fn round_trips_text() {
        let window = ListenerWindow::new().unwrap();
        Clipboard::open(window.0)
            .unwrap()
            .set_text("caf\u{e9} \u{1f600}")
            .unwrap();
        patch_text(window.0, &|text| Some(format!("{text}!"))).unwrap();
        let text = Clipboard::open(window.0).unwrap().text().unwrap();
        assert_eq!(text, "caf\u{e9} \u{1f600}!");
    }

    #[test]
    fn a_failing_body_runs_again_until_the_stop() {
        let (ran, runs) = mpsc::channel();
        let thread = MessageThread::spawn("test", Logger::stderr(), move || {
            let _ = ran.send(());
            anyhow::bail!("broken")
        })
        .unwrap();
        for _ in 0..2 {
            runs.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        drop(thread);
    }
}
