//! The strip's window: a child of the taskbar, left of the notification area.
//! It shares Explorer's input queue, so its thread must never block.

use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc, Mutex,
        atomic::{AtomicIsize, Ordering::Relaxed},
    },
    thread,
};

use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{
            AC_SRC_ALPHA, BLENDFUNCTION, CreateCompatibleDC, DeleteDC, MapWindowPoints,
            SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

use crate::{
    popup::{self, View},
    render::{Renderer, Section},
    status::{self, Sources, State},
};

const EXIT_CODE: i32 = 42;
const TRACK_TIMER: usize = 1;
const HOVER_TIMER: usize = 2;
const TRACK_INTERVAL: u32 = 1000;
const HOVER_INTERVAL: u32 = 50;
const WM_CHANGED: u32 = WM_APP;

/// The strip's current window, for [`under_cursor`].
static WINDOW: AtomicIsize = AtomicIsize::new(0);

struct Strip {
    owner: HWND,
    popup: HWND,
    state: Arc<Mutex<State>>,
    taskbar: Cell<HWND>,
    window: Cell<HWND>,
    /// The notification area's left edge, top and height in the taskbar.
    anchor: Cell<(i32, i32, i32)>,
    hovered: Cell<Option<usize>>,
    pressed: Cell<bool>,
    sections: RefCell<Vec<Section>>,
    renderer: RefCell<Option<Renderer>>,
}

thread_local! {
    static STRIP: RefCell<Option<&'static Strip>> = const { RefCell::new(None) };
}

fn with_strip(action: impl FnOnce(&Strip)) {
    if let Some(strip) = STRIP.with(|strip| *strip.borrow()) {
        action(strip);
    }
}

/// Runs the strip on its own thread. A click on it toggles `popup`.
pub fn start(popup: HWND, sources: Sources) {
    let popup = popup.0 as isize;
    thread::spawn(move || {
        // The strip's window goes away with Explorer, this one stays: it owns
        // the timers and the menu.
        let owner = unsafe {
            register(
                w!("RaphiiWinUtilsStripOwner"),
                Default::default(),
                Some(owner_proc),
            );
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("RaphiiWinUtilsStripOwner"),
                None,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .expect("could not make the strip's owner window")
        };
        let target = owner.0 as isize;
        let state = status::watch(sources, move || post(HWND(target as _), WM_CHANGED, 0));
        let strip = Box::leak(Box::new(Strip {
            owner,
            popup: HWND(popup as _),
            state,
            taskbar: Cell::default(),
            window: Cell::default(),
            anchor: Cell::default(),
            hovered: Cell::default(),
            pressed: Cell::default(),
            sections: RefCell::default(),
            renderer: RefCell::default(),
        }));
        STRIP.set(Some(strip));
        unsafe {
            register(
                w!("RaphiiWinUtilsStrip"),
                Default::default(),
                Some(strip_proc),
            );
            SetTimer(Some(owner), TRACK_TIMER, TRACK_INTERVAL, None);
        }
        strip.track();
        crate::run_messages();
    });
}

pub fn register(class: PCWSTR, style: WNDCLASS_STYLES, procedure: WNDPROC) {
    unsafe {
        RegisterClassW(&WNDCLASSW {
            style,
            lpfnWndProc: procedure,
            hInstance: GetModuleHandleW(None).unwrap().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            lpszClassName: class,
            ..Default::default()
        });
    }
}

pub fn post(window: HWND, message: u32, value: usize) {
    let _ = unsafe { PostMessageW(Some(window), message, WPARAM(value), LPARAM(0)) };
}

pub fn under_cursor() -> bool {
    let mut cursor = POINT::default();
    unsafe {
        GetCursorPos(&mut cursor).is_ok()
            && WindowFromPoint(cursor).0 as isize == WINDOW.load(Relaxed)
            && WINDOW.load(Relaxed) != 0
    }
}

impl Strip {
    /// Follows the notification area. Its icons move it, and an Explorer
    /// restart replaces the taskbar and destroys the strip's window with it.
    fn track(&self) {
        unsafe {
            let Ok(taskbar) = FindWindowW(w!("Shell_TrayWnd"), None) else {
                return;
            };
            if taskbar != self.taskbar.get() || !IsWindow(Some(self.window.get())).as_bool() {
                if !self.window.get().is_invalid() {
                    let _ = DestroyWindow(self.window.get());
                }
                let Ok(window) = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_NOACTIVATE,
                    w!("RaphiiWinUtilsStrip"),
                    w!("RaphiiWinUtils"),
                    WS_CHILD | WS_CLIPSIBLINGS,
                    0,
                    0,
                    0,
                    0,
                    Some(taskbar),
                    None,
                    None,
                    None,
                ) else {
                    return;
                };
                self.window.set(window);
                WINDOW.store(window.0 as isize, Relaxed);
                self.taskbar.set(taskbar);
                self.anchor.set((0, 0, 0));
            }

            let mut area = [POINT::default(); 2];
            let Ok(notify) = FindWindowExW(Some(taskbar), None, w!("TrayNotifyWnd"), None) else {
                return;
            };
            if GetWindowRect(notify, area.as_mut_ptr().cast()).is_err() {
                return;
            }
            MapWindowPoints(None, Some(taskbar), &mut area);
            let anchor = (area[0].x, area[0].y, area[1].y - area[0].y);
            if anchor == self.anchor.get() {
                // The taskbar reorders its children, which can bury the strip.
                let _ = SetWindowPos(
                    self.window.get(),
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                return;
            }
            self.anchor.set(anchor);
        }
        self.show();
    }

    fn show(&self) {
        let (right, top, height) = self.anchor.get();
        if height == 0 {
            return;
        }
        let window = self.window.get();
        let state = self.state.lock().unwrap().clone();
        let drawn = {
            let mut renderer = self.renderer.borrow_mut();
            let dpi = unsafe { GetDpiForWindow(window) }.max(96);
            if renderer.as_ref().is_none_or(|renderer| renderer.dpi != dpi) {
                *renderer = Some(Renderer::new(dpi));
            }
            renderer
                .as_ref()
                .unwrap()
                .draw(&state, height, self.hovered.get(), self.pressed.get())
        };
        self.sections.borrow_mut().clone_from(&drawn.sections);
        unsafe {
            let _ = SetWindowPos(
                window,
                Some(HWND_TOP),
                right - drawn.width,
                top,
                drawn.width,
                drawn.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let dc = CreateCompatibleDC(None);
            let previous = SelectObject(dc, drawn.bitmap.into());
            let blend = BLENDFUNCTION {
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            let _ = UpdateLayeredWindow(
                window,
                None,
                None,
                Some(&SIZE {
                    cx: drawn.width,
                    cy: drawn.height,
                }),
                Some(dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(dc, previous);
            let _ = DeleteDC(dc);
        }
    }

    /// The part under a mouse message's position that opens something.
    fn section_at(&self, position: LPARAM) -> Option<(usize, View)> {
        let mut x = i32::from(position.0 as i16);
        for (index, section) in self.sections.borrow().iter().enumerate() {
            if x < section.width {
                return Some((index, section.view?));
            }
            x -= section.width;
        }
        None
    }

    fn hover(&self, section: Option<usize>) {
        if self.hovered.replace(section) != section {
            self.pressed.set(false);
            self.show();
        }
    }

    fn press(&self, pressed: bool) {
        if self.pressed.replace(pressed) != pressed {
            self.show();
        }
    }
}

fn show_menu(owner: HWND) {
    unsafe {
        let menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Exit"));
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        // A menu whose owner is not in front stays open on a click elsewhere.
        let _ = SetForegroundWindow(owner);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN;
        let chosen = TrackPopupMenuEx(menu, flags.0, cursor.x, cursor.y, owner, None);
        let _ = DestroyMenu(menu);
        if chosen.0 == 1 {
            std::process::exit(EXIT_CODE);
        }
    }
}

extern "system" fn owner_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TIMER if wparam.0 == TRACK_TIMER => with_strip(Strip::track),
        WM_TIMER if !under_cursor() => {
            let _ = unsafe { KillTimer(Some(window), HOVER_TIMER) };
            with_strip(|strip| strip.hover(None));
        }
        WM_CHANGED => with_strip(Strip::show),
        WM_RBUTTONUP => show_menu(window),
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}

extern "system" fn strip_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => with_strip(|strip| {
            unsafe { SetTimer(Some(strip.owner), HOVER_TIMER, HOVER_INTERVAL, None) };
            strip.hover(strip.section_at(lparam).map(|(index, _)| index));
        }),
        WM_LBUTTONDOWN => with_strip(|strip| strip.press(true)),
        WM_LBUTTONUP => with_strip(|strip| {
            strip.press(false);
            if let Some((_, view)) = strip.section_at(lparam) {
                post(strip.popup, popup::WM_TOGGLE, view as usize);
            }
        }),
        WM_RBUTTONUP => with_strip(|strip| post(strip.owner, WM_RBUTTONUP, 0)),
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}
