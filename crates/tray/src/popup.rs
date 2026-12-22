//! The popup: a borderless window at the bottom right of the screen that
//! hosts the NSH app of `ui/`. It is made once and only hidden, so opening it
//! is instant.

use std::{
    cell::{Cell, OnceCell},
    rc::Rc,
    time::Instant,
};

use nsh_platform_windows::{AppOptions, AppView, Appearance, Bundle, set_ui_sets};
use serde_json::json;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        },
        System::Ole::OleInitialize,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus, VK_LBUTTON},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use crate::strip;

/// `WPARAM` is the [`View`] to open.
pub const WM_TOGGLE: u32 = WM_APP;
const WM_LEFT: u32 = WM_APP + 1;

const SIZE_POINTS: (i32, i32) = (1020, 788);
const MARGIN: i32 = 4;
const FADE_MS: f32 = 140.0;
const FADE_TIMER: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum View {
    Home,
    Audio,
}

#[derive(Clone, Copy, PartialEq)]
enum Fade {
    None,
    In(Instant),
    Out(Instant),
}

struct Popup {
    app: Rc<AppView>,
    fade: Cell<Fade>,
    hidden: Box<dyn Fn()>,
}

thread_local! {
    static POPUP: OnceCell<Popup> = const { OnceCell::new() };
}

fn with_popup(action: impl FnOnce(&Popup)) {
    POPUP.with(|popup| popup.get().map(action));
}

/// Makes the hidden popup on this thread, which must run a message loop.
/// `hidden` is called each time the popup went away.
pub fn create(base: &str, appearance: Option<Appearance>, hidden: impl Fn() + 'static) -> HWND {
    unsafe {
        OleInitialize(None).unwrap();
        strip::register(w!("RaphiiWinUtilsPopup"), CS_DROPSHADOW, Some(popup_proc));
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            w!("RaphiiWinUtilsPopup"),
            w!("RaphiiWinUtils"),
            WS_POPUP | WS_BORDER | WS_CLIPCHILDREN,
            0,
            0,
            SIZE_POINTS.0,
            SIZE_POINTS.1,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of_val(&corner) as u32,
        );

        set_ui_sets(vec![nsh_base::registry()]);
        let app = AppView::new(
            Some(window),
            AppOptions {
                app_id: "co.raphii.winutils".into(),
                appearance: appearance.unwrap_or(Appearance::System),
                ..Default::default()
            },
        )
        .unwrap();
        let params = json!({ "baseUrl": base.trim_end_matches('/') });
        app.host().set_params(params.as_object().unwrap().clone());
        // The bytecode comes from this crate's build script.
        let code = include_bytes!(concat!(env!("OUT_DIR"), "/app.nshc"));
        app.load(Bundle::bytecode(code.to_vec()).into());
        let mut client = RECT::default();
        let _ = GetClientRect(window, &mut client);
        let _ = MoveWindow(app.hwnd(), 0, 0, client.right, client.bottom, true);
        POPUP.with(|popup| {
            let _ = popup.set(Popup {
                app,
                fade: Cell::new(Fade::None),
                hidden: Box::new(hidden),
            });
        });
        window
    }
}

impl Popup {
    fn toggle(&self, window: HWND, view: View) {
        unsafe {
            if IsWindowVisible(window).as_bool() {
                return self.hide(window);
            }
            let name = match view {
                View::Home => "home",
                View::Audio => "audio",
            };
            self.app
                .host()
                .send("open", json!({ "view": name }))
                .unwrap();

            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(monitor, &mut info);
            let (mut dpi, mut _y) = (96, 96);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut _y);
            let px = |points: i32| points * dpi as i32 / 96;
            let area = info.rcWork;
            let width = px(SIZE_POINTS.0).min(area.right - area.left - 2 * px(MARGIN));
            let height = px(SIZE_POINTS.1).min(area.bottom - area.top - 2 * px(MARGIN));
            let (x, y) = (
                area.right - width - px(MARGIN),
                area.bottom - height - px(MARGIN),
            );

            set_opacity(window, 0.0);
            // Moving to a display of another scale resizes the window once
            // more, which the second call sets right.
            for _ in 0..2 {
                let _ = SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE,
                );
            }
            let _ = ShowWindow(window, SW_SHOW);
            let _ = SetForegroundWindow(window);
            self.start_fade(window, Fade::In(Instant::now()));
        }
    }

    fn hide(&self, window: HWND) {
        let visible = unsafe { IsWindowVisible(window) }.as_bool();
        if visible && !matches!(self.fade.get(), Fade::Out(_)) {
            self.start_fade(window, Fade::Out(Instant::now()));
        }
    }

    fn start_fade(&self, window: HWND, fade: Fade) {
        self.fade.set(fade);
        unsafe { SetTimer(Some(window), FADE_TIMER, 15, None) };
    }

    fn step_fade(&self, window: HWND) {
        let progress = |start: Instant| (start.elapsed().as_secs_f32() * 1000.0 / FADE_MS).min(1.0);
        let (opacity, done) = match self.fade.get() {
            Fade::None => return,
            Fade::In(start) => (progress(start), progress(start) == 1.0),
            Fade::Out(start) => (1.0 - progress(start), progress(start) == 1.0),
        };
        set_opacity(window, opacity);
        if !done {
            return;
        }
        let _ = unsafe { KillTimer(Some(window), FADE_TIMER) };
        if matches!(self.fade.replace(Fade::None), Fade::Out(_)) {
            let _ = unsafe { ShowWindow(window, SW_HIDE) };
            (self.hidden)();
        }
    }
}

fn set_opacity(window: HWND, opacity: f32) {
    let _ = unsafe {
        SetLayeredWindowAttributes(window, COLORREF(0), (opacity * 255.0) as u8, LWA_ALPHA)
    };
}

/// Whether the popup lost the user: not to a dialog of its own, nor to the
/// press on the strip that is about to toggle it.
fn abandoned(window: HWND) -> bool {
    unsafe {
        let front = GetForegroundWindow();
        let pressing_strip = strip::under_cursor() && GetAsyncKeyState(VK_LBUTTON.0.into()) < 0;
        GetAncestor(front, GA_ROOTOWNER) != window && !pressing_strip
    }
}

extern "system" fn popup_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TOGGLE => {
            let view = if wparam.0 == View::Audio as usize {
                View::Audio
            } else {
                View::Home
            };
            with_popup(|popup| popup.toggle(window, view));
        }
        // The window that takes over is only known after this message.
        WM_ACTIVATE if wparam.0 as u32 & 0xffff == WA_INACTIVE => strip::post(window, WM_LEFT, 0),
        WM_ACTIVATE => with_popup(|popup| {
            let _ = unsafe { SetFocus(Some(popup.app.hwnd())) };
        }),
        WM_LEFT if abandoned(window) => with_popup(|popup| popup.hide(window)),
        WM_TIMER => with_popup(|popup| popup.step_fade(window)),
        WM_SIZE => with_popup(|popup| {
            let (width, height) = (lparam.0 as u16, (lparam.0 >> 16) as u16);
            let _ =
                unsafe { MoveWindow(popup.app.hwnd(), 0, 0, width.into(), height.into(), true) };
        }),
        WM_CLOSE => with_popup(|popup| popup.hide(window)),
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use windows::Win32::{
        Graphics::Gdi::*,
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    };

    use super::*;
    use crate::render;

    fn pump(time: Duration) {
        let start = Instant::now();
        let mut message = MSG::default();
        while start.elapsed() < time {
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn app_window() -> HWND {
        POPUP.with(|popup| popup.get().unwrap().app.hwnd())
    }

    fn mouse(message: u32, buttons: usize, x: i32, y: i32) {
        let scale = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(app_window()) } as i32;
        let position = (y * scale / 96) << 16 | (x * scale / 96) & 0xffff;
        let _ = unsafe {
            PostMessageW(
                Some(app_window()),
                message,
                WPARAM(buttons),
                LPARAM(position as isize),
            )
        };
        pump(Duration::from_millis(30));
    }

    fn drag(from: (i32, i32), to: (i32, i32)) {
        mouse(WM_MOUSEMOVE, 0, from.0, from.1);
        mouse(WM_LBUTTONDOWN, 1, from.0, from.1);
        for step in 1..=8 {
            let along = |from: i32, to: i32| from + (to - from) * step / 8;
            mouse(WM_MOUSEMOVE, 1, along(from.0, to.0), along(from.1, to.1));
        }
        mouse(WM_LBUTTONUP, 0, to.0, to.1);
    }

    fn capture(window: HWND, path: &std::path::Path) {
        const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
        unsafe {
            let mut area = RECT::default();
            GetWindowRect(window, &mut area).unwrap();
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(None);
            let bitmap =
                CreateCompatibleBitmap(screen, area.right - area.left, area.bottom - area.top);
            SelectObject(dc, bitmap.into());
            assert!(PrintWindow(window, dc, PW_RENDERFULLCONTENT).as_bool());
            let _ = DeleteDC(dc);
            render::Renderer::new(96);
            render::save_png(bitmap, path);
        }
    }

    /// Runs the steps of `POPUP_STEPS` on the popup against `POPUP_BASE`:
    /// `open <view>`, `click <x> <y>`, `press <x> <y>`, `release <x> <y>`, `drag <x> <y> <x> <y>`,
    /// `wheel <x> <y> <notches>`, `wait <ms>`, `hide <ms>` and `shot <file>`,
    /// one per line.
    #[test]
    #[ignore = "needs a server; takes screenshots to look at"]
    fn drive() {
        let var = |name| std::env::var(name).unwrap();
        let appearance = if var("POPUP_THEME") == "light" {
            Appearance::Light
        } else {
            Appearance::Dark
        };
        log::set_logger(&crate::Log).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
        let window = create(&var("POPUP_BASE"), Some(appearance), || {});
        // All but invisible and click-through, so it is in nobody's way.
        set_opacity(window, 0.004);
        unsafe {
            let style = GetWindowLongPtrW(window, GWL_EXSTYLE) | WS_EX_TRANSPARENT.0 as isize;
            SetWindowLongPtrW(window, GWL_EXSTYLE, style);
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        }
        pump(Duration::from_secs(2));
        for step in var("POPUP_STEPS").lines() {
            let words: Vec<_> = step.split_whitespace().collect();
            let number = |index: usize| words[index].parse::<i32>().unwrap();
            match words[0] {
                "open" => POPUP.with(|popup| {
                    let host = popup.get().unwrap().app.host();
                    host.send("open", json!({ "view": words[1] })).unwrap();
                }),
                "click" => drag((number(1), number(2)), (number(1), number(2))),
                "press" => {
                    mouse(WM_MOUSEMOVE, 0, number(1), number(2));
                    mouse(WM_LBUTTONDOWN, 1, number(1), number(2));
                }
                "release" => mouse(WM_LBUTTONUP, 0, number(1), number(2)),
                "drag" => drag((number(1), number(2)), (number(3), number(4))),
                "wheel" => unsafe {
                    let mut at = POINT {
                        x: number(1),
                        y: number(2),
                    };
                    let _ = ClientToScreen(app_window(), &mut at);
                    let notches = (number(3) * 120) << 16;
                    let position = LPARAM((at.y << 16 | at.x & 0xffff) as isize);
                    let _ = PostMessageW(
                        Some(app_window()),
                        WM_MOUSEWHEEL,
                        WPARAM(notches as usize),
                        position,
                    );
                },
                "wait" => pump(Duration::from_millis(number(1) as u64)),
                "hide" => unsafe {
                    let _ = ShowWindow(window, SW_HIDE);
                    pump(Duration::from_millis(number(1) as u64));
                    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                },
                "shot" => capture(window, &PathBuf::from(words[1])),
                other => panic!("unknown step {other}"),
            }
            pump(Duration::from_millis(400));
        }
    }
}
