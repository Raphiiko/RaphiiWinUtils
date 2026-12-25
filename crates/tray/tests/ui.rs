//! The popup's app without a window, against a pretend service.

use std::{
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use nsh_engine::{Bundle, EngineConfig, HostChannel, HttpBody, HttpRequest, Points, Size};
use nsh_testing::{
    DialogAnswer, Headless, StubHandler, StubNetwork, StubReply, StubResponse, StubRoute,
};
use serde_json::{Value, json};

static APP: LazyLock<Bundle> = LazyLock::new(|| compile("ui/App.tsx"));

fn compile(entry: &str) -> Bundle {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join(entry);
    nsh_testing::compile_tsx(entry, &[nsh_base::registry()]).unwrap()
}

type Sent = Arc<Mutex<Vec<(String, Value)>>>;

struct Popup {
    app: Headless,
    /// Everything but the reads, as `POST /path` with its JSON body.
    sent: Sent,
}

fn answer(route: &str) -> Value {
    match route {
        "GET /health" => json!({ "ok": true }),
        "GET /audio/modes" => json!({
            "modes": [
                { "id": "tws", "name": "TWS", "outputDeviceName": "Earbuds", "mic": "desktop" },
                { "id": "desk-speakers", "name": "Desk Speakers", "outputDeviceName": "Speakers", "mic": "desktop" },
            ],
            "active": "tws",
            "mics": [{ "id": "desktop", "name": "Desk" }, { "id": "lav", "name": "Lav" }],
            "activeMic": "desktop",
        }),
        "GET /audio/volumes" => json!({ "channels": [
            { "name": "System", "volumePercent": 28, "muted": false },
            { "name": "Music", "volumePercent": 12, "muted": true },
        ] }),
        "GET /dictation-mute" => json!({ "available": true, "enabled": true, "connected": true }),
        "GET /audio/apps" => json!({
            "channels": ["System", "Music"],
            "defaultChannel": "System",
            "apps": [
                { "path": r"C:\a\Steam.exe", "name": "Steam", "channel": null, "playing": true, "playsOn": [] },
                { "path": r"C:\a\Zen.exe", "name": "Zen", "channel": "Music", "playing": false, "playsOn": [] },
            ],
        }),
        "GET /api/wallpaper/monitors" => json!({
            "monitors": [
                { "id": "m1", "x": 0, "y": 0, "width": 1920, "height": 1080, "name": "Left", "connector": "HDMI" },
                { "id": "m2", "x": 1920, "y": 0, "width": 1920, "height": 1080, "name": "Right", "connector": "HDMI" },
            ],
            "hidden": [],
        }),
        "GET /api/wallpaper/library" => {
            json!({ "files": [{ "file": "a b.png", "sizeBytes": 2_097_152 }] })
        }
        "GET /api/wallpaper/current" => json!({ "assignments": [assignment("m1")] }),
        "GET /api/wallpaper/presets" => json!({ "presets": { "Night": [assignment("m2")] } }),
        "PUT /api/wallpaper/hidden" => json!({ "hidden": ["m2"] }),
        "POST /dictation-mute" => json!({ "available": true, "enabled": false, "connected": true }),
        "POST /api/wallpaper/apply" => json!({ "applied": ["m1"], "errors": [] }),
        _ if !route.starts_with("GET") => json!({ "ok": true }),
        other => panic!("unexpected {other}"),
    }
}

fn assignment(monitor: &str) -> Value {
    json!({ "monitorId": monitor, "file": "a b.png", "crop": { "x": 0, "y": 0, "width": 16, "height": 9 } })
}

fn open(view: &str) -> Popup {
    let sent = Sent::default();
    let record = sent.clone();
    let handler: StubHandler = Arc::new(move |request: HttpRequest, reply: StubReply| {
        let route = format!(
            "{} {}",
            request.method,
            request.url.trim_start_matches("http://service")
        );
        let mut response = StubResponse::default();
        response.status = 200;
        response.body = answer(&route).to_string().into_bytes();
        if request.method != "GET" {
            let body = match request.body {
                HttpBody::Bytes(bytes) => serde_json::from_slice(&bytes).unwrap(),
                _ => Value::Null,
            };
            record.lock().unwrap().push((route, body));
        }
        reply.send(response);
    });
    let routes = ["GET", "POST", "PUT", "DELETE"].map(|method| {
        (
            format!("{method} http://service/*"),
            StubRoute::Handler(handler.clone()),
        )
    });
    let host = HostChannel::new();
    host.set_params(
        json!({ "baseUrl": "http://service" })
            .as_object()
            .unwrap()
            .clone(),
    );
    let mut app = Headless::start(EngineConfig {
        ui_sets: vec![nsh_base::registry()],
        viewport: Size::new(Points(1020.0), Points(788.0)),
        network: Some(Arc::new(StubNetwork::new(routes))),
        host,
        ..EngineConfig::new(APP.clone())
    })
    .unwrap();
    app.wait_for("Service online").unwrap();
    app.send_host_event("open", json!({ "view": view }))
        .unwrap();
    Popup { app, sent }
}

impl Popup {
    /// The requests sent since the last call.
    fn sent(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }

    fn sees(&self, texts: &[&str]) {
        for text in texts {
            assert!(
                self.app.shows(text),
                "no \"{text}\" in {:?}",
                self.app.screen().texts()
            );
        }
    }
}

fn sent(route: &str, body: Value) -> Vec<(String, Value)> {
    vec![(route.into(), body)]
}

#[test]
fn home_sums_up_and_leads_to_the_views() {
    let mut popup = open("home");
    popup.sees(&["Audio · TWS", "Now: TWS", "1 of 2 monitors set"]);
    popup.app.press("text:Now: TWS").unwrap();
    popup.app.wait_for("CHANNEL LEVELS").unwrap();
    assert_eq!(popup.sent(), []);
}

#[test]
fn audio_switches_what_is_pressed() {
    let mut popup = open("audio");
    popup.sees(&[
        "28",
        "12",
        "Desk Speakers",
        "Earbuds",
        "Dictation mute on",
        "1 on System · 1 on other channels",
    ]);

    popup.app.press("text:Speakers").unwrap();
    popup
        .app
        .wait_for("Audio output set to Desk Speakers.")
        .unwrap();
    assert_eq!(
        popup.sent(),
        sent("POST /audio/modes/desk-speakers", Value::Null)
    );

    popup.app.press("text:Lav").unwrap();
    popup.app.wait_for("Mic set to Lav.").unwrap();
    assert_eq!(popup.sent(), sent("POST /audio/mics/lav", Value::Null));

    popup.app.press("Dictation mute on").unwrap();
    popup.app.wait_for("Dictation mute off").unwrap();
    assert_eq!(
        popup.sent(),
        sent("POST /dictation-mute", json!({ "enabled": false }))
    );

    popup.app.press("System volume up").unwrap();
    popup.app.wait_for("35").unwrap();

    popup.app.press("Unmute Music").unwrap();
    popup.app.wait_for("label:Mute Music").unwrap();
    popup.app.press("Mute Music").unwrap();
    popup.app.wait_for("label:Unmute Music").unwrap();
    popup.app.press("Music volume up").unwrap();
    popup.app.wait_for("label:Mute Music").unwrap();
}

#[test]
fn an_app_moves_to_the_channel_pressed() {
    let mut popup = open("apps");
    popup.sees(&["Steam", "System", "Music"]);
    popup.app.press("label:Steam").unwrap();
    popup.app.press("id:column-Music").unwrap();
    let moved = json!({ "path": r"C:\a\Steam.exe", "channel": "Music" });
    assert_eq!(popup.sent(), sent("POST /audio/apps/channel", moved));
}

#[test]
fn wallpapers_are_set_up_saved_and_applied() {
    let mut popup = open("wallpapers");
    popup.sees(&["1 of 2 set", "Night", "1 monitor", "Crop for monitor 1"]);

    popup.app.press("Set wallpapers").unwrap();
    popup
        .app
        .wait_for("Wallpapers set on 1 monitor(s).")
        .unwrap();
    assert_eq!(
        popup.sent(),
        sent(
            "POST /api/wallpaper/apply",
            json!({ "assignments": [assignment("m1")] })
        )
    );

    popup.app.press("label:Night").unwrap();
    popup.app.press("Save preset").unwrap();
    popup.app.wait_for("Update preset").unwrap();
    popup.app.clear("label:Preset name").unwrap();
    popup.app.type_text("label:Preset name", "Day 1").unwrap();
    popup.app.press("Save new preset").unwrap();
    popup.app.wait_for("Saved \"Day 1\".").unwrap();
    let saved = json!({ "assignments": [assignment("m2")] });
    assert_eq!(
        popup.sent(),
        sent("PUT /api/wallpaper/presets/Day%201", saved)
    );

    popup.app.press("Manage monitors").unwrap();
    popup.app.press("Hide Right at 1920, 0").unwrap();
    popup.app.wait_for("0 of 1 set").unwrap();
    assert_eq!(
        popup.sent(),
        sent("PUT /api/wallpaper/hidden", json!({ "monitorIds": ["m2"] }))
    );
}

#[test]
fn an_image_is_deleted_only_when_confirmed() {
    let mut popup = open("wallpapers");
    popup.app.press("Images").unwrap();
    popup.sees(&["2.0 MB"]);
    popup.app.press("Delete a b.png").unwrap();
    assert_eq!(popup.sent(), []);

    popup
        .app
        .on_dialog(|_| DialogAnswer::Press("Delete".into()));
    popup.app.press("Delete a b.png").unwrap();
    popup.app.wait_for("0 of 2 set").unwrap();
    assert_eq!(
        popup.sent(),
        sent("DELETE /api/wallpaper/library/a%20b.png", Value::Null)
    );
}

#[test]
fn crops_keep_their_shape_and_stay_inside_the_image() {
    let mut app = Headless::start(EngineConfig::new(compile("tests/crop.tsx"))).unwrap();
    app.wait_for_within("text:scale 0.5", Duration::from_secs(5))
        .unwrap();
    let crop =
        |x, y, width, height| format!(r#"{{"x":{x},"y":{y},"width":{width},"height":{height}}}"#);
    let mut texts = app.screen().texts().into_iter().map(String::from);
    assert_eq!(
        texts.next(),
        Some(format!("square {}", crop(1000, 0, 2000, 2000)))
    );
    assert_eq!(
        texts.next(),
        Some(format!("wide {}", crop(0, 500, 4000, 1000)))
    );
    assert_eq!(
        texts.next(),
        Some(format!("moved {}", crop(2000, 0, 2000, 2000)))
    );
    assert_eq!(
        texts.next(),
        Some(format!("half {}", crop(500, 500, 1000, 1000)))
    );
}
