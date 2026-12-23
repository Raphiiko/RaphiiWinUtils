use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt;
use gpui::{
    Bounds, Capslock, DispatchEventResult, ForegroundExecutor, GpuSpecs, Modifiers, MouseButton,
    MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformAtlas,
    PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow, Point, PromptButton,
    PromptLevel, RequestFrameOptions, Scene, Size, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowControlArea, WindowParams, point, px,
};
use gpui_windows::OffscreenRenderer;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use crate::{
    pointer::{Input, Position},
    stage::Stage,
};

const FRAME_INTERVAL: Duration = Duration::from_micros(11_111);

type RequestFrameCallback = Box<dyn FnMut(RequestFrameOptions)>;
type InputCallback = Box<dyn FnMut(PlatformInput) -> DispatchEventResult>;

/// Where the mouse is while no controller points at the card.
const AWAY: Position = (-1.0, -1.0);

struct State {
    renderer: RefCell<OffscreenRenderer>,
    stage: Rc<RefCell<Stage>>,
    mouse: Cell<Position>,
    input: RefCell<Option<InputCallback>>,
    bounds: Bounds<Pixels>,
    scale_factor: f32,
    request_frame: RefCell<Option<RequestFrameCallback>>,
    frame_demanded: Cell<bool>,
    frame_loop_running: Cell<bool>,
    executor: ForegroundExecutor,
}

/// A GPUI window without a desktop window: frames render into an offscreen D3D11 texture that is
/// handed to a SteamVR overlay.
///
/// Frames are demand driven. A frame loop runs while GPUI wants frames or while the overlay is
/// visible (it moves the overlay with the head every tick), and stops otherwise.
pub struct OverlayWindow {
    state: Rc<State>,
    input_handler: Option<PlatformInputHandler>,
}

impl OverlayWindow {
    pub fn new(
        params: WindowParams,
        stage: Rc<RefCell<Stage>>,
        executor: ForegroundExecutor,
    ) -> Result<Self> {
        let scale_factor = 1.0;
        let mut renderer = OffscreenRenderer::new(stage.borrow().adapter())?;
        renderer.resize(params.bounds.size.to_device_pixels(scale_factor))?;
        Ok(Self {
            state: Rc::new(State {
                renderer: RefCell::new(renderer),
                stage,
                mouse: Cell::new(AWAY),
                input: RefCell::new(None),
                bounds: params.bounds,
                scale_factor,
                request_frame: RefCell::new(None),
                frame_demanded: Cell::new(false),
                frame_loop_running: Cell::new(false),
                executor,
            }),
            input_handler: None,
        })
    }
}

impl State {
    fn demand_frame(self: &Rc<Self>) {
        self.frame_demanded.set(true);
        self.ensure_frame_loop();
    }

    fn ensure_frame_loop(self: &Rc<Self>) {
        if self.frame_loop_running.replace(true) {
            return;
        }
        let state = self.clone();
        self.executor
            .spawn(async move {
                let mut ticks = frame_ticks();
                while ticks.next().await.is_some() {
                    if state.frame_demanded.replace(false) {
                        state.request_frame();
                    }
                    let (visible, inputs) = state.stage.borrow_mut().tick();
                    for input in inputs {
                        state.send_input(input);
                    }
                    if !visible && !state.frame_demanded.get() {
                        break;
                    }
                }
                state.frame_loop_running.set(false);
            })
            .detach();
    }

    fn request_frame(&self) {
        let Some(mut callback) = self.request_frame.borrow_mut().take() else {
            return;
        };
        callback(RequestFrameOptions {
            require_presentation: false,
            force_render: false,
        });
        self.request_frame.borrow_mut().get_or_insert(callback);
    }

    /// Plays what a controller did as the mouse of this window.
    fn send_input(&self, input: Input) {
        let at = match input {
            Input::Move(at) | Input::Press(at) | Input::Release(at) => at,
            Input::Leave { .. } => AWAY,
        };
        if self.mouse.replace(at) == at && matches!(input, Input::Move(_)) {
            return;
        }
        let position = point(px(at.0), px(at.1));
        let modifiers = Modifiers::default();
        let release = PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
        });
        match input {
            Input::Move(_) => self.dispatch(PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            })),
            Input::Press(_) => self.dispatch(PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            })),
            Input::Release(_) => self.dispatch(release),
            Input::Leave { pressed } => {
                // Released outside every element, so it is not a click.
                if pressed {
                    self.dispatch(release);
                }
                self.dispatch(PlatformInput::MouseExited(MouseExitEvent {
                    position,
                    pressed_button: None,
                    modifiers,
                }));
            }
        }
    }

    fn dispatch(&self, input: PlatformInput) {
        let Some(mut callback) = self.input.borrow_mut().take() else {
            return;
        };
        callback(input);
        self.input.borrow_mut().get_or_insert(callback);
    }

    fn draw(&self, scene: &Scene) {
        let mut renderer = self.renderer.borrow_mut();
        match renderer.draw(scene) {
            Ok(()) => self.stage.borrow_mut().ui_drawn(renderer.texture()),
            Err(error) => eprintln!("Could not draw the UI: {error:#}"),
        }
    }
}

/// Ticks at the overlay's frame rate until the receiver is dropped. A tick is skipped while the
/// previous one is still waiting.
///
/// GPUI's timers only fire on the ~15.6 ms system tick, whatever the timer resolution is. A
/// thread's sleep follows it.
fn frame_ticks() -> mpsc::Receiver<()> {
    let (mut sender, ticks) = mpsc::channel(0);
    std::thread::spawn(move || {
        let _resolution = TimerResolution::raise();
        let mut next = Instant::now();
        loop {
            next = (next + FRAME_INTERVAL).max(Instant::now());
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            if sender.try_send(()).is_err_and(|err| err.is_disconnected()) {
                break;
            }
        }
    });
    ticks
}

/// Requests the 1 ms timer resolution for as long as it lives.
struct TimerResolution;

impl TimerResolution {
    fn raise() -> Self {
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}

impl raw_window_handle::HasWindowHandle for OverlayWindow {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}

impl raw_window_handle::HasDisplayHandle for OverlayWindow {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}

impl PlatformWindow for OverlayWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.state.bounds
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.state.bounds)
    }

    fn content_size(&self) -> Size<Pixels> {
        self.state.bounds.size
    }

    fn resize(&mut self, _size: Size<Pixels>) {}

    fn scale_factor(&self) -> f32 {
        self.state.scale_factor
    }

    fn appearance(&self) -> WindowAppearance {
        WindowAppearance::Dark
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        None
    }

    fn mouse_position(&self) -> Point<Pixels> {
        let (x, y) = self.state.mouse.get();
        point(px(x), px(y))
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers::default()
    }

    fn capslock(&self) -> Capslock {
        Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self, _token: Option<&str>) -> bool {
        false
    }

    fn is_active(&self) -> bool {
        false
    }

    fn is_hovered(&self) -> bool {
        self.state.mouse.get() != AWAY
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Transparent
    }

    fn set_title(&mut self, _title: &str) {}

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    fn is_fullscreen(&self) -> bool {
        false
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let state = Rc::downgrade(&self.state);
        Some(Rc::new(move || {
            if let Some(state) = state.upgrade() {
                state.demand_frame();
            }
        }))
    }

    fn schedule_frame(&self) {
        self.state.demand_frame();
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        *self.state.request_frame.borrow_mut() = Some(callback);
        self.state.demand_frame();
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        *self.state.input.borrow_mut() = Some(callback);
    }

    fn on_active_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}
    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}
    fn on_resize(&self, _callback: Box<dyn FnMut(Size<Pixels>, f32)>) {}
    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}
    fn on_should_close(&self, _callback: Box<dyn FnMut() -> bool>) {}
    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }
    fn on_close(&self, _callback: Box<dyn FnOnce()>) {}
    fn on_appearance_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn draw(&self, scene: &Scene) {
        self.state.draw(scene);
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.state.renderer.borrow().sprite_atlas()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn get_raw_handle(&self) -> windows::Win32::Foundation::HWND {
        Default::default()
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.state.renderer.borrow().gpu_specs().ok()
    }
}
