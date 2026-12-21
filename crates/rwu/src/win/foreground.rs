//! Which window holds the foreground, and keystrokes sent to it.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use tokio::sync::watch;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, WPARAM},
        System::Threading::{
            GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
                VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_F1, VK_LCONTROL, VK_LEFT,
                VK_LMENU, VK_LSHIFT, VK_LWIN, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5,
                VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS,
                VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::{
                EVENT_OBJECT_NAMECHANGE, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow,
                GetWindowThreadProcessId, InternalGetWindowText, PostThreadMessageW, SetTimer,
                WINEVENT_OUTOFCONTEXT, WM_APP, WM_TIMER,
            },
        },
    },
    core::PWSTR,
};

use super::clipboard::{MessageThread, next_message};
use crate::{logger::Logger, types::Foreground};

const POLL_MS: u32 = 2000;
const FOREGROUND_CHANGED: u32 = WM_APP;

/// Reports foreground changes until it is dropped. While the watcher is broken the foreground reads
/// as unknown.
pub struct ForegroundWatcher {
    _thread: MessageThread,
}

impl ForegroundWatcher {
    pub fn start(log: &Logger) -> Result<(Self, watch::Receiver<Foreground>)> {
        let (sender, receiver) = watch::channel(current());
        let _thread = MessageThread::spawn("foreground", log.child("foreground"), move || {
            let result = watch_foreground(|foreground| publish(&sender, foreground));
            publish(&sender, Foreground::default());
            result
        })?;
        Ok((Self { _thread }, receiver))
    }
}

fn publish(sender: &watch::Sender<Foreground>, next: Foreground) {
    sender.send_if_modified(|foreground| {
        let changed = *foreground != next;
        *foreground = next;
        changed
    });
}

fn watch_foreground(publish: impl Fn(Foreground)) -> Result<()> {
    // A window's title changes without the foreground changing, so both events are hooked. The
    // timer covers an event that never arrives.
    let _hooks = [
        Hook::new(EVENT_SYSTEM_FOREGROUND)?,
        Hook::new(EVENT_OBJECT_NAMECHANGE)?,
    ];
    unsafe { SetTimer(None, 0, POLL_MS, None) };
    publish(current());
    while let Some(message) = next_message()? {
        if matches!(message.message, FOREGROUND_CHANGED | WM_TIMER) {
            publish(current());
        }
    }
    Ok(())
}

struct Hook(HWINEVENTHOOK);

impl Hook {
    fn new(event: u32) -> Result<Self> {
        let flags = WINEVENT_OUTOFCONTEXT;
        let hook = unsafe { SetWinEventHook(event, event, None, Some(on_event), 0, 0, flags) };
        ensure!(!hook.is_invalid(), "SetWinEventHook failed");
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

/// Windows calls this on the hooking thread, from inside its message loop.
unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    unsafe {
        if event == EVENT_SYSTEM_FOREGROUND || window == GetForegroundWindow() {
            let thread = GetCurrentThreadId();
            let _ = PostThreadMessageW(thread, FOREGROUND_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

fn current() -> Foreground {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return Foreground::default();
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    // Unlike GetWindowText this sends no message, so it cannot wait on a window of this process.
    let mut title = [0; 1024];
    let length = unsafe { InternalGetWindowText(window, &mut title) }.max(0) as usize;
    Foreground {
        process: process_name(pid),
        title: (length > 0).then(|| String::from_utf16_lossy(&title[..length])),
        pid,
    }
}

/// `None` when the process just ended or refuses to be opened.
fn process_name(pid: u32) -> Option<String> {
    let mut path = [0; 1024];
    let mut length = path.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        result.ok()?;
    }
    let path = String::from_utf16_lossy(&path[..length as usize]);
    let name = Path::new(&path).file_stem()?.to_str()?;
    Some(name.to_lowercase())
}

/// Sends a key combination such as "ctrl+shift+m" to the foreground window.
pub fn send_hotkey(keys: &str) -> Result<()> {
    let keys = parse_hotkey(keys)?;
    let down = keys.iter().map(|&key| key_input(key, false));
    let up = keys.iter().rev().map(|&key| key_input(key, true));
    let inputs: Vec<INPUT> = down.chain(up).collect();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
    ensure!(
        sent == inputs.len(),
        "SendInput sent {sent} of {} events",
        inputs.len()
    );
    Ok(())
}

fn key_input(key: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                ..Default::default()
            },
        },
    }
}

/// The modifiers in order, then the key.
fn parse_hotkey(combo: &str) -> Result<Vec<VIRTUAL_KEY>> {
    let lower = combo.to_lowercase();
    let mut parts: Vec<&str> = lower
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let key = parts.pop().context("Empty key combination")?;
    let mut keys = Vec::new();
    for part in parts {
        let modifier = match part {
            "ctrl" | "control" => VK_LCONTROL,
            "alt" => VK_LMENU,
            "shift" => VK_LSHIFT,
            "win" => VK_LWIN,
            _ => bail!("Unknown key combination: {combo}"),
        };
        if !keys.contains(&modifier) {
            keys.push(modifier);
        }
    }
    keys.push(parse_key(key).with_context(|| format!("Unknown key combination: {combo}"))?);
    Ok(keys)
}

fn parse_key(key: &str) -> Option<VIRTUAL_KEY> {
    Some(match key {
        "space" => VK_SPACE,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "escape" | "esc" => VK_ESCAPE,
        "backspace" => VK_BACK,
        "delete" => VK_DELETE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "[" | "lbracket" => VK_OEM_4,
        "]" | "rbracket" => VK_OEM_6,
        "," => VK_OEM_COMMA,
        "." => VK_OEM_PERIOD,
        "/" => VK_OEM_2,
        ";" => VK_OEM_1,
        "'" => VK_OEM_7,
        "-" => VK_OEM_MINUS,
        "=" => VK_OEM_PLUS,
        "`" => VK_OEM_3,
        "\\" => VK_OEM_5,
        _ => match key.as_bytes() {
            // Letters and digits have their uppercase ASCII code as key code.
            [c] if c.is_ascii_alphanumeric() => VIRTUAL_KEY(c.to_ascii_uppercase().into()),
            [b'f', number @ ..] => {
                let number: u16 = std::str::from_utf8(number).ok()?.parse().ok()?;
                if !(1..=24).contains(&number) {
                    return None;
                }
                VIRTUAL_KEY(VK_F1.0 + number - 1)
            }
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_the_current_window_and_stops() {
        let (watcher, foreground) = ForegroundWatcher::start(&Logger::stderr()).unwrap();
        let window = unsafe { GetForegroundWindow() };
        let seen = foreground.borrow().clone();
        // The desktop can be locked, and the user can switch windows during the test.
        if !window.is_invalid() && window == unsafe { GetForegroundWindow() } {
            assert_ne!(seen.pid, 0);
            println!("foreground process: {:?}", seen.process);
        }
        drop(watcher);
        assert_eq!(*foreground.borrow(), Foreground::default());
        assert!(foreground.has_changed().is_err(), "the thread ended");
    }

    #[test]
    fn names_this_process() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_stem().unwrap().to_str().unwrap().to_lowercase();
        assert_eq!(process_name(std::process::id()), Some(name));
    }

    #[test]
    fn parses_key_combinations() {
        for (combo, expected) in [
            ("ctrl+shift+m", vec![0xA2, 0xA0, 0x4D]),
            ("Ctrl + control + Z", vec![0xA2, 0x5A]),
            ("win+alt+[", vec![0x5B, 0xA4, 0xDB]),
            ("f1", vec![0x70]),
            ("F24", vec![0x87]),
            ("f", vec![0x46]),
            ("7", vec![0x37]),
        ] {
            let keys: Vec<u16> = parse_hotkey(combo).unwrap().iter().map(|k| k.0).collect();
            assert_eq!(keys, expected, "{combo}");
        }
        for combo in ["", "+", "m+ctrl+z", "hyper+a", "ctrl+f25", "f0", "\u{e9}"] {
            assert!(parse_hotkey(combo).is_err(), "{combo}");
        }
    }

    #[test]
    #[ignore = "presses F24"]
    fn sends_a_key() {
        send_hotkey("f24").unwrap();
    }
}
