//! Shows the doorbell in SteamVR. The service starts this program while SteamVR runs and writes
//! `ring`, `person` or `hide` lines to its stdin.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod compositor;
mod layout;
mod platform;
mod pointer;
mod stage;
mod video;
mod vr;
mod window;

use std::{cell::RefCell, io::BufRead, path::PathBuf, rc::Rc, time::Duration};

use anyhow::{Context as _, Result};
use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures_util::{FutureExt, StreamExt};
use gpui::{
    AppContext, Application, AsyncApp, Bounds, WindowBounds, WindowHandle, WindowOptions, point,
    px, size,
};
use nsh_platform_gpui::{AppOptions, AppView, Appearance, Bundle};
use serde_json::{Value, json};

use platform::OverlayPlatform;
use stage::{Event, Stage};
use video::Camera;
use vr::Vr;

const CONNECT_ATTEMPTS: u32 = 30;
const CONNECT_RETRY: Duration = Duration::from_secs(1);
const STEAMVR_POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Command {
    Show(&'static str),
    Hide,
    Quit,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut next = |name| {
        args.next()
            .with_context(|| format!("Missing argument {name}"))
    };
    let files_dir = PathBuf::from(next("files-dir")?);
    let camera = Camera {
        server: next("go2rtc-address")?,
        quick: next("quick-stream")?,
        sharp: next("sharp-stream")?,
    };
    let vr = connect(&files_dir)?;
    let (commands, received) = unbounded();
    let from_service = commands.clone();
    std::thread::spawn(move || read_commands(&from_service));
    let (events, stage_events) = unbounded();
    let stage = Rc::new(RefCell::new(Stage::new(Some(vr), camera, events)));
    run(stage.clone(), commands, async move |overlay, cx| {
        present(&stage, &overlay, received, stage_events, cx).await;
        if let Some(vr) = stage.borrow().vr() {
            vr.shutdown();
        }
    })
}

/// Opens the overlay window and quits once `body` is done with it.
fn run(
    stage: Rc<RefCell<Stage>>,
    commands: UnboundedSender<Command>,
    body: impl AsyncFnOnce(WindowHandle<AppView>, &mut AsyncApp) + 'static,
) -> Result<()> {
    let failure = Rc::new(RefCell::new(None));
    let failed = failure.clone();
    let platform = OverlayPlatform::new(stage)?;
    Application::with_platform(Rc::new(platform)).run(move |cx| {
        cx.spawn(async move |cx| {
            match open_window(commands, cx) {
                Ok(overlay) => body(overlay, cx).await,
                Err(error) => *failed.borrow_mut() = Some(error),
            }
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    failure.take().map_or(Ok(()), Err)
}

fn open_window(
    commands: UnboundedSender<Command>,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<AppView>> {
    let options = AppOptions {
        app_id: "co.raphii.winutils.overlay".into(),
        appearance: Appearance::Dark,
        inline_root: true,
        transparent: true,
        ..Default::default()
    };
    let bounds = Bounds::new(
        point(px(0.0), px(0.0)),
        size(px(layout::WIDTH), px(layout::HEIGHT)),
    );
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            // The window never has focus, and VR needs full rate animations.
            inactive_frame_interval: None,
            ..Default::default()
        },
        |window, cx| {
            cx.new(|cx| {
                let view = AppView::new(options, window, cx);
                view.on_error(|error| eprintln!("UI: {error}"));
                view.host().handle("dismiss", move |call| {
                    _ = commands.unbounded_send(Command::Hide);
                    call.resolve(Value::Null);
                });
                view.load(bundle().into());
                view
            })
        },
    )
}

fn bundle() -> Bundle {
    let app: Value = serde_json::from_str(include_str!("../ui/nsh.json")).expect("nsh.json");
    Bundle::source(include_str!(concat!(env!("OUT_DIR"), "/overlay.js")).into())
        .with_capabilities_json(Some(&app["capabilities"].to_string()))
        .expect("the capabilities in nsh.json")
}

/// Follows the service and the stage until SteamVR or the service quits.
async fn present(
    stage: &RefCell<Stage>,
    overlay: &WindowHandle<AppView>,
    mut commands: UnboundedReceiver<Command>,
    mut events: UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    let timers = cx.background_executor().clone();
    loop {
        futures_util::select_biased! {
            command = commands.next() => match command {
                Some(Command::Show(kind)) => {
                    stage.borrow_mut().show();
                    send(overlay, "visit", json!({ "kind": kind }), cx);
                    // Starts the frame loop, also when the UI has nothing new to draw.
                    _ = overlay.update(cx, |_, window, _| window.refresh());
                }
                Some(Command::Hide) => stage.borrow_mut().hide(),
                Some(Command::Quit) | None => return,
            },
            event = events.next() => match event {
                Some(Event::Live(live)) => send(overlay, "video", json!({ "live": live }), cx),
                Some(Event::Gone) => send(overlay, "gone", Value::Null, cx),
                None => return,
            },
            () = timers.timer(STEAMVR_POLL).fuse() => {
                if stage.borrow().vr().is_some_and(Vr::quitting) {
                    return;
                }
            }
        }
    }
}

fn send(overlay: &WindowHandle<AppView>, name: &str, data: Value, cx: &mut AsyncApp) {
    let sent = overlay.update(cx, |view, _, _| view.host().send(name, data));
    if let Ok(Err(error)) = sent {
        eprintln!("Could not send {name} to the UI: {error}");
    }
}

/// SteamVR takes a while to accept apps after its process starts.
fn connect(files_dir: &std::path::Path) -> Result<Vr> {
    let mut attempt = 1;
    loop {
        match Vr::connect(files_dir) {
            Err(_) if attempt < CONNECT_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(CONNECT_RETRY);
            }
            result => return result.context("Could not connect to SteamVR"),
        }
    }
}

/// Forwards the service's lines. The service closing the pipe ends the program.
fn read_commands(commands: &UnboundedSender<Command>) {
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let command = match line.trim() {
            "ring" => Command::Show("ring"),
            "person" => Command::Show("person"),
            "hide" => Command::Hide,
            other => {
                eprintln!("Unknown command {other:?}");
                continue;
            }
        };
        _ = commands.unbounded_send(command);
    }
    _ = commands.unbounded_send(Command::Quit);
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, SystemTime};

    use nsh_engine::{Clock, EngineConfig, Points, Size};
    use nsh_testing::Headless;

    use super::*;

    fn start() -> Headless {
        let mut app = Headless::start(EngineConfig {
            viewport: Size::new(Points(layout::WIDTH), Points(layout::HEIGHT)),
            clock: Clock::manual(SystemTime::now()),
            ..EngineConfig::new(bundle())
        })
        .unwrap();
        app.pause_clock().unwrap();
        app
    }

    fn visit(app: &mut Headless, kind: &str) {
        app.send_host_event("visit", json!({ "kind": kind }))
            .unwrap();
        app.run_for(Duration::from_millis(400)).unwrap();
    }

    #[test]
    fn names_the_visit_and_how_long_ago_it_was() {
        let mut app = start();
        visit(&mut app, "person");
        assert!(app.shows("Someone is at the door"));
        assert!(app.shows("Just now"));
        app.run_for(Duration::from_secs(20)).unwrap();
        assert!(app.shows("20 seconds ago"));

        visit(&mut app, "ring");
        assert!(app.shows("Someone rang the doorbell"));
        assert!(app.shows("Just now"));
    }

    #[test]
    fn says_so_while_the_video_does_not_move() {
        let mut app = start();
        visit(&mut app, "ring");
        assert!(!app.shows("Live"));
        app.run_for(Duration::from_secs(3)).unwrap();
        assert!(app.shows("Waiting for the camera"));
        app.send_host_event("video", json!({ "live": true }))
            .unwrap();
        app.run_for(Duration::from_millis(600)).unwrap();
        assert!(app.shows("Live"));
        assert!(!app.shows("Waiting for the camera"));
    }

    /// The compositor draws the video, so the UI must leave its place open.
    #[test]
    fn the_ui_and_the_compositor_agree_on_the_layout() {
        let mut app = start();
        visit(&mut app, "ring");
        let screen = app.screen();
        for (id, x, y, width, height) in [
            (
                "id:card",
                layout::MARGIN,
                layout::MARGIN,
                layout::VIDEO_WIDTH,
                layout::CARD_HEIGHT,
            ),
            (
                "id:video",
                layout::MARGIN,
                layout::MARGIN,
                layout::VIDEO_WIDTH,
                layout::VIDEO_HEIGHT,
            ),
        ] {
            let bounds = screen.layout(id).unwrap().unwrap().bounds;
            assert_eq!(
                [
                    bounds.origin.x,
                    bounds.origin.y,
                    bounds.size.width,
                    bounds.size.height
                ],
                [x, y, width, height].map(Points),
                "{id}"
            );
        }
    }

    /// A hidden card that keeps drawing would cost the game GPU time.
    #[test]
    fn draws_nothing_before_a_visit_and_after_a_click_on_dismiss() {
        use crate::pointer::Hand;
        let camera = Camera {
            server: "127.0.0.1:1".into(),
            quick: String::new(),
            sharp: String::new(),
        };
        let (events, stage_events) = unbounded();
        let (commands, received) = unbounded();
        let stage = Rc::new(RefCell::new(Stage::new(None, camera, events)));
        let counts = Rc::new(RefCell::new(Vec::new()));
        let (counted, watched, script) = (counts.clone(), stage.clone(), commands.clone());
        run(stage.clone(), commands, async move |overlay, cx| {
            let timers = cx.background_executor().clone();
            cx.spawn(async move |_| {
                let pause = async |ms| timers.timer(Duration::from_millis(ms)).await;
                let count = || counted.borrow_mut().push(watched.borrow().ui_frames);
                pause(1000).await;
                count();
                pause(1000).await;
                count();
                script.unbounded_send(Command::Show("ring")).unwrap();
                pause(1000).await;
                count();
                // Pulling the trigger moves the aim.
                for step in 0..12 {
                    watched.borrow_mut().test_hands[1] = Hand {
                        at: Some((900.0 + 8.0 * step as f32, 882.0)),
                        trigger: (4..8).contains(&step),
                    };
                    pause(30).await;
                }
                pause(1000).await;
                count();
                pause(1000).await;
                count();
                script.unbounded_send(Command::Quit).unwrap();
            })
            .detach();
            present(&stage, &overlay, received, stage_events, cx).await;
        })
        .unwrap();
        let counts = counts.borrow();
        assert_eq!(counts[0], counts[1], "before a visit");
        assert!(counts[2] > counts[1] + 10, "during a visit: {counts:?}");
        assert_eq!(counts[3], counts[4], "after a visit");
    }

    /// Plays a visit with the real doorbell and saves frames, without SteamVR.
    #[test]
    #[ignore = "needs the doorbell and OVERLAY_PREVIEW_DIR"]
    fn preview() {
        let dir = PathBuf::from(std::env::var_os("OVERLAY_PREVIEW_DIR").unwrap());
        let camera = Camera {
            server: "192.168.1.222:1984".into(),
            quick: "bedroom_doorbell".into(),
            sharp: "doorbell".into(),
        };
        let (events, stage_events) = unbounded();
        let (commands, received) = unbounded();
        let stage = Rc::new(RefCell::new(Stage::new(None, camera, events)));
        let saved = Rc::new(RefCell::new(0));
        let script = {
            let (stage, commands, saved) = (stage.clone(), commands.clone(), saved.clone());
            async move |timers: gpui::BackgroundExecutor| {
                use crate::pointer::Hand;
                let button = Some((940.0, 882.0));
                let hand = |at, trigger| Hand { at, trigger };
                let steps: [(u64, &str, Option<Command>, [Hand; 2]); 9] = [
                    (500, "", Some(Command::Show("person")), Default::default()),
                    (150, "1-appearing", None, Default::default()),
                    (1800, "2-person", None, Default::default()),
                    (100, "", Some(Command::Show("ring")), Default::default()),
                    (
                        5000,
                        "3-ring",
                        None,
                        [hand(Some((400.0, 500.0)), false), Hand::default()],
                    ),
                    (
                        300,
                        "4-hover",
                        None,
                        [hand(Some((400.0, 500.0)), false), hand(button, false)],
                    ),
                    (200, "5-press", None, [Hand::default(), hand(button, true)]),
                    (
                        100,
                        "6-leaving",
                        None,
                        [Hand::default(), hand(button, false)],
                    ),
                    (600, "", None, Default::default()),
                ];
                for (wait, name, command, hands) in steps {
                    stage.borrow_mut().test_hands = hands;
                    if let Some(command) = command {
                        commands.unbounded_send(command).unwrap();
                    }
                    timers.timer(Duration::from_millis(wait)).await;
                    if !name.is_empty() {
                        let image = stage.borrow().read_back().unwrap();
                        image.save(dir.join(format!("{name}.png"))).unwrap();
                        *saved.borrow_mut() += 1;
                    }
                }
                assert!(
                    !stage.borrow_mut().tick().0,
                    "the click takes the card down"
                );
                commands.unbounded_send(Command::Quit).unwrap();
            }
        };
        let started = Instant::now();
        run(stage.clone(), commands, async move |overlay, cx| {
            let timers = cx.background_executor().clone();
            cx.foreground_executor()
                .spawn(async move { script(timers).await })
                .detach();
            present(&stage, &overlay, received, stage_events, cx).await;
        })
        .unwrap();
        println!("took {:?}", started.elapsed());
        assert_eq!(*saved.borrow(), 6);
    }

    /// Idles, shows the card and idles again, so the cost of each can be measured from outside.
    #[test]
    #[ignore = "needs the doorbell, for measuring"]
    fn hold() {
        let camera = Camera {
            server: "192.168.1.222:1984".into(),
            quick: "bedroom_doorbell".into(),
            sharp: "doorbell".into(),
        };
        let (events, stage_events) = unbounded();
        let (commands, received) = unbounded();
        let stage = Rc::new(RefCell::new(Stage::new(None, camera, events)));
        let script = commands.clone();
        std::thread::spawn(move || {
            for (wait, command) in [
                (12, Command::Show("ring")),
                (18, Command::Hide),
                (12, Command::Quit),
            ] {
                std::thread::sleep(Duration::from_secs(wait));
                println!("{command:?}");
                script.unbounded_send(command).unwrap();
            }
        });
        run(stage.clone(), commands, async move |overlay, cx| {
            present(&stage, &overlay, received, stage_events, cx).await;
        })
        .unwrap();
    }
}
