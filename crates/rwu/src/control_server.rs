//! The local HTTP API: Home Assistant, llama-swap, the git push hook and the user interface use it.

use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    config::ControlConfig,
    logger::Logger,
    types::{
        AudioModes, ChannelVolumes, DictationControl, LevelChange, QwenPermission, RequestError,
        SavedAudioState, UpdateChecks,
    },
    wallpaper::{DesktopError, WallpaperService, to_number},
};

const BIND_ATTEMPTS: u32 = 20;
const BIND_RETRY_DELAY: Duration = Duration::from_millis(250);

pub struct ControlDeps {
    pub config: ControlConfig,
    pub data_dir: PathBuf,
    pub modes: Arc<dyn AudioModes>,
    pub channels: Arc<dyn ChannelVolumes>,
    pub dictation: Arc<dyn DictationControl>,
    pub qwen: Arc<dyn QwenPermission>,
    pub updater: Arc<dyn UpdateChecks>,
    pub wallpapers: Arc<WallpaperService>,
    pub log: Logger,
}

type Deps = State<Arc<ControlDeps>>;

pub struct ControlServer {
    addr: SocketAddr,
    stopping: CancellationToken,
    task: JoinHandle<()>,
}

/// Listens on `config.host` and `config.port`. The caller checks `config.enabled`.
pub async fn start(deps: ControlDeps) -> Result<ControlServer> {
    let deps = ControlDeps {
        log: deps.log.child("control"),
        ..deps
    };
    let listener = bind(&deps.config).await?;
    let addr = listener.local_addr()?;
    let log = deps.log.clone();
    log.info(
        "Control API listening",
        json!({"host": deps.config.host, "port": addr.port()}),
    );
    let stopping = CancellationToken::new();
    let stopped = stopping.clone().cancelled_owned();
    let router = router(Arc::new(deps));
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(stopped);
        if let Err(error) = server.await {
            log.error("Control API failed", json!({"error": error.to_string()}));
        }
    });
    Ok(ControlServer {
        addr,
        stopping,
        task,
    })
}

impl ControlServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting requests and gives running ones a moment to finish.
    pub async fn stop(mut self) {
        self.stopping.cancel();
        if tokio::time::timeout(Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
    }
}

/// Retries, because the previous process may still hold the port right after a restart.
async fn bind(config: &ControlConfig) -> Result<TcpListener> {
    let mut attempt = 1;
    loop {
        match TcpListener::bind((config.host.as_str(), config.port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) if attempt == BIND_ATTEMPTS => {
                return Err(error).with_context(|| {
                    format!("Could not listen on {}:{}", config.host, config.port)
                });
            }
            Err(_) => attempt += 1,
        }
        tokio::time::sleep(BIND_RETRY_DELAY).await;
    }
}

fn router(deps: Arc<ControlDeps>) -> Router {
    let not_found = || async { (StatusCode::NOT_FOUND, "NOT_FOUND") };
    let wallpaper = Router::new()
        .route("/monitors", get(list_monitors))
        .route("/hidden", put(set_hidden))
        .route(
            "/library",
            get(list_library)
                .post(add_image)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/library/{file}", get(read_image).delete(remove_image))
        .route("/current", get(list_current))
        .route("/presets", get(list_presets))
        .route("/presets/{name}", put(save_preset))
        .route("/apply", post(apply_wallpapers));
    Router::new()
        .route("/health", get(health))
        .route("/update/check", post(check_for_update))
        .route("/qwen/load-permission", get(qwen_permission))
        .route("/dictation-mute", get(dictation_status).post(set_dictation))
        .route("/audio/modes", get(list_modes))
        .route("/audio/modes/{id}", post(apply_mode))
        .route("/audio/mics/{id}", post(apply_mic))
        .route("/audio/volumes", get(list_volumes))
        .route("/audio/volumes/ws", get(stream_volumes))
        .route("/audio/volumes/{name}", post(set_volume))
        .route("/audio/apps", get(list_apps))
        .route("/audio/apps/channel", post(set_app_channel))
        .route("/audio/apps/icon", get(app_icon))
        .nest("/api/wallpaper", wallpaper)
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(middleware::from_fn(run_to_completion))
        .with_state(deps)
}

/// A client that hangs up cancels its request, which must not stop a mode switch halfway.
async fn run_to_completion(request: Request, next: Next) -> Response {
    tokio::spawn(next.run(request))
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The JSON body, or null when the request is not declared as JSON. That declaration is what makes
/// a browser ask before a website may post here, so a body without it must not be parsed.
struct Body(Value);

impl<S: Send + Sync> FromRequest<S> for Body {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let is_json = has_content_type(request.headers(), "application/json");
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        if !is_json || bytes.is_empty() {
            return Ok(Self(Value::Null));
        }
        serde_json::from_slice(&bytes)
            .map(Self)
            .map_err(|_| (StatusCode::BAD_REQUEST, "Bad Request").into_response())
    }
}

impl Body {
    fn parse<T: DeserializeOwned>(self) -> Result<T, Response> {
        serde_json::from_value(self.0).map_err(|error| invalid_input(&error.to_string()))
    }
}

fn has_content_type(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
}

fn invalid_input(message: &str) -> Response {
    let body = json!({"type": "validation", "message": message});
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn is_request_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RequestError>().is_some()
}

// ---- Service ----

async fn health(State(deps): Deps) -> Json<Value> {
    Json(json!({"ok": true, "service": "RaphiiWinUtils", "updater": deps.updater.status()}))
}

async fn check_for_update(State(deps): Deps) -> Response {
    let accepted = deps.updater.request_check("control-api");
    let status = if accepted {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CONFLICT
    };
    reply(
        status,
        json!({"accepted": accepted, "updater": deps.updater.status()}),
    )
}

async fn qwen_permission(State(deps): Deps) -> Json<Value> {
    Json(deps.qwen.load_permission().await)
}

async fn dictation_status(State(deps): Deps) -> Json<Value> {
    Json(deps.dictation.status())
}

async fn set_dictation(State(deps): Deps, body: Body) -> Result<Json<Value>, Response> {
    #[derive(Deserialize)]
    struct Input {
        enabled: bool,
    }
    let input: Input = body.parse()?;
    if let Err(error) = deps.dictation.set_enabled(input.enabled).await {
        let error = format!("{error:#}");
        deps.log
            .error("Failed to switch dictation mute", json!({"error": error}));
        return Err(reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": error}),
        ));
    }
    Ok(Json(deps.dictation.status()))
}

// ---- Audio ----

async fn list_modes(State(deps): Deps) -> Json<Value> {
    let saved = SavedAudioState::load(&deps.data_dir);
    Json(json!({
        "modes": deps.modes.list_modes(),
        "active": saved.mode,
        "mics": deps.modes.list_mics(),
        "activeMic": saved.mic
    }))
}

async fn apply_mode(State(deps): Deps, Path(id): Path<String>) -> Response {
    match deps.modes.apply_mode(&id).await {
        Ok(mode) => reply(StatusCode::OK, json!({"applied": true, "mode": mode})),
        Err(error) => switch_failed(&deps, "Failed to apply audio mode", &error),
    }
}

async fn apply_mic(State(deps): Deps, Path(id): Path<String>) -> Response {
    match deps.modes.apply_mic(&id).await {
        Ok(mic) => reply(StatusCode::OK, json!({"applied": true, "mic": mic})),
        Err(error) => switch_failed(&deps, "Failed to apply audio mic", &error),
    }
}

fn switch_failed(deps: &ControlDeps, message: &str, error: &anyhow::Error) -> Response {
    if is_request_error(error) {
        let body = json!({"applied": false, "error": error.to_string()});
        return reply(StatusCode::NOT_FOUND, body);
    }
    deps.log
        .error(message, json!({"error": format!("{error:#}")}));
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"applied": false, "error": message}),
    )
}

async fn list_volumes(State(deps): Deps) -> Json<Value> {
    let channels: Vec<_> = deps
        .channels
        .list_states()
        .into_iter()
        .map(|state| {
            json!({
                "name": state.channel_name,
                "volumePercent": state.endpoint.volume_percent,
                "muted": state.muted
            })
        })
        .collect();
    Json(json!({"channels": channels}))
}

async fn set_volume(State(deps): Deps, Path(name): Path<String>, Body(body): Body) -> Response {
    let muted = body["muted"].as_bool();
    let only_mutes = muted.is_some() && body["volumePercent"].is_null();
    let volume = (!only_mutes).then(|| to_number(&body["volumePercent"]));
    match apply_level(&deps, &name, volume, muted).await {
        Ok(()) => reply(StatusCode::ACCEPTED, json!({"accepted": true})),
        Err(error) if is_request_error(&error) => reply(
            StatusCode::BAD_REQUEST,
            json!({"accepted": false, "error": error.to_string()}),
        ),
        Err(error) => {
            let message = "Failed to set audio channel volume";
            deps.log
                .error(message, json!({"error": format!("{error:#}")}));
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"accepted": false, "error": message}),
            )
        }
    }
}

async fn apply_level(
    deps: &ControlDeps,
    channel: &str,
    volume: Option<f64>,
    muted: Option<bool>,
) -> Result<()> {
    let valid = |volume: f64| volume.fract() == 0.0 && (0.0..=100.0).contains(&volume);
    if let Some(volume) = volume
        && !valid(volume)
    {
        let known = deps
            .channels
            .channel_names()
            .iter()
            .any(|name| name.eq_ignore_ascii_case(channel));
        return Err(if known {
            RequestError::InvalidVolume(volume.to_string()).into()
        } else {
            RequestError::UnknownChannel(channel.into()).into()
        });
    }
    let change = LevelChange {
        volume_percent: volume.map(|volume| volume as u32),
        muted,
    };
    deps.channels.set_level(channel, change).await
}

async fn stream_volumes(State(deps): Deps, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| volume_socket(deps, socket))
}

/// Volumes apply side by side, so a slider's newer values reach the audio thread while an older
/// one still runs, and it can skip the ones in between.
async fn volume_socket(deps: Arc<ControlDeps>, mut socket: WebSocket) {
    let mut running = FuturesUnordered::new();
    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => running.push(streamed_volume(&deps, text.to_string())),
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            Some(reply) = running.next() => {
                if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    while running.next().await.is_some() {}
}

async fn streamed_volume(deps: &ControlDeps, text: String) -> Value {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        channel: String,
        volume_percent: Option<u32>,
        muted: Option<bool>,
        sequence: u64,
    }
    let input: Input = match serde_json::from_str(&text) {
        Ok(input) => input,
        Err(error) => {
            return json!({"type": "validation", "on": "message", "message": error.to_string()});
        }
    };
    let volume = input.volume_percent.map(f64::from);
    let Err(error) = apply_level(deps, &input.channel, volume, input.muted).await else {
        return json!({
            "type": "volume-applied",
            "channel": input.channel,
            "volumePercent": input.volume_percent,
            "sequence": input.sequence
        });
    };
    deps.log.error(
        "Failed to set streamed audio channel volume",
        json!({"channel": input.channel, "error": format!("{error:#}")}),
    );
    let message = if is_request_error(&error) {
        error.to_string()
    } else {
        "Failed to set audio channel volume".into()
    };
    json!({
        "type": "volume-error",
        "channel": input.channel,
        "sequence": input.sequence,
        "error": message
    })
}

async fn list_apps(State(deps): Deps) -> Response {
    match deps.channels.list_apps().await {
        Ok(apps) => reply(
            StatusCode::OK,
            json!({
                "channels": deps.channels.channel_names(),
                "defaultChannel": deps.channels.default_channel(),
                "apps": apps
            }),
        ),
        Err(error) => {
            let error = format!("{error:#}");
            deps.log
                .error("Failed to list audio apps", json!({"error": error}));
            reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": error}))
        }
    }
}

async fn set_app_channel(State(deps): Deps, body: Body) -> Result<Response, Response> {
    #[derive(Deserialize)]
    struct Input {
        path: String,
        channel: String,
    }
    let input: Input = body.parse()?;
    let Err(error) = deps
        .channels
        .set_app_channel(&input.path, &input.channel)
        .await
    else {
        return Ok(reply(StatusCode::OK, json!({"applied": true})));
    };
    let status = if is_request_error(&error) {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let error = format!("{error:#}");
    deps.log.error(
        "Failed to route app audio",
        json!({"path": input.path, "channel": input.channel, "error": error}),
    );
    Ok(reply(status, json!({"applied": false, "error": error})))
}

async fn app_icon(State(deps): Deps, Query(query): Query<HashMap<String, String>>) -> Response {
    let Some(path) = query.get("path") else {
        return invalid_input("Expected query parameter 'path'");
    };
    let error = match deps.channels.app_icon(path).await {
        Ok(Some(png)) => {
            let headers = [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "max-age=86400"),
            ];
            return (headers, png).into_response();
        }
        Ok(None) => "App has no icon".into(),
        Err(error) => format!("{error:#}"),
    };
    reply(StatusCode::NOT_FOUND, json!({"error": error}))
}

// ---- Wallpapers ----

/// Runs the blocking wallpaper work off the async threads and answers its errors.
async fn wallpaper<T: IntoResponse + Send + 'static>(
    deps: &ControlDeps,
    work: impl FnOnce(&WallpaperService) -> Result<T> + Send + 'static,
) -> Response {
    let service = deps.wallpapers.clone();
    let error = match tokio::task::spawn_blocking(move || work(&service)).await {
        Ok(Ok(body)) => return body.into_response(),
        Ok(Err(error)) => error,
        Err(panic) => panic.into(),
    };
    if is_request_error(&error) {
        return reply(StatusCode::BAD_REQUEST, json!({"error": error.to_string()}));
    }
    let detail = format!("{error:#}");
    deps.log
        .error("Wallpaper request failed", json!({"error": detail}));
    if error.downcast_ref::<DesktopError>().is_some() {
        return reply(StatusCode::BAD_GATEWAY, json!({"error": detail}));
    }
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "Wallpaper request failed"}),
    )
}

async fn list_monitors(State(deps): Deps) -> Response {
    wallpaper(&deps, |service| {
        Ok(Json(
            json!({"monitors": service.list_monitors()?, "hidden": service.list_hidden()}),
        ))
    })
    .await
}

async fn set_hidden(State(deps): Deps, Body(body): Body) -> Response {
    wallpaper(&deps, move |service| {
        Ok(Json(
            json!({"hidden": service.set_hidden(&body["monitorIds"])?}),
        ))
    })
    .await
}

async fn list_library(State(deps): Deps) -> Response {
    wallpaper(&deps, |service| {
        Ok(Json(json!({"files": service.list_library()?})))
    })
    .await
}

async fn read_image(State(deps): Deps, Path(file): Path<String>) -> Response {
    wallpaper(&deps, move |service| {
        let (bytes, content_type) = service.read_image(&file)?;
        let headers = [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ];
        Ok((headers, bytes))
    })
    .await
}

/// Takes the raw image bytes as the body and the file name as `?name=`.
async fn add_image(
    State(deps): Deps,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    wallpaper(&deps, move |service| {
        if !has_content_type(&headers, "application/octet-stream") {
            let message = "Expected raw image bytes as the body";
            return Err(RequestError::Wallpaper(message.into()).into());
        }
        let name = query.get("name").map(String::as_str);
        Ok(Json(service.add_image(name, &bytes)?))
    })
    .await
}

async fn remove_image(State(deps): Deps, Path(file): Path<String>) -> Response {
    wallpaper(&deps, move |service| {
        Ok(Json(json!({"file": service.remove_image(&file)?})))
    })
    .await
}

async fn list_current(State(deps): Deps) -> Response {
    wallpaper(&deps, |service| {
        Ok(Json(json!({"assignments": service.list_current()})))
    })
    .await
}

async fn list_presets(State(deps): Deps) -> Response {
    wallpaper(&deps, |service| {
        Ok(Json(json!({"presets": service.list_presets()})))
    })
    .await
}

async fn save_preset(State(deps): Deps, Path(name): Path<String>, Body(body): Body) -> Response {
    wallpaper(&deps, move |service| {
        Ok(Json(
            json!({"preset": service.save_preset(&name, &body["assignments"])?}),
        ))
    })
    .await
}

async fn apply_wallpapers(State(deps): Deps, Body(body): Body) -> Response {
    wallpaper(&deps, move |service| {
        Ok(Json(service.apply(&body["assignments"])?))
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use anyhow::bail;
    use async_trait::async_trait;
    use futures_util::SinkExt;
    use reqwest::Method;
    use tokio::sync::broadcast;

    use super::*;
    use crate::types::{AppChannelRoute, ChannelState, Endpoint, MicSummary, ModeSummary};
    use crate::win::wallpaper::Applied;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        enabled: Mutex<bool>,
    }

    impl Fake {
        fn call(&self, text: String) {
            self.calls.lock().unwrap().push(text);
        }
    }

    fn mode(id: &str) -> ModeSummary {
        ModeSummary {
            id: id.into(),
            name: "Desk".into(),
            output_device_name: "Speakers".into(),
            mic: "lav".into(),
        }
    }

    fn mic(id: &str) -> MicSummary {
        MicSummary {
            id: id.into(),
            name: "Lav".into(),
            input_slot: "WIN2".into(),
        }
    }

    #[async_trait]
    impl AudioModes for Fake {
        fn list_modes(&self) -> Vec<ModeSummary> {
            vec![mode("desk")]
        }
        fn list_mics(&self) -> Vec<MicSummary> {
            vec![mic("lav")]
        }
        async fn apply_mode(&self, id: &str) -> Result<ModeSummary> {
            match id {
                "desk" => Ok(mode(id)),
                "slow" => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    self.call("slow".into());
                    Ok(mode(id))
                }
                "broken" => bail!("Matrix is gone"),
                _ => Err(RequestError::UnknownMode(id.into()).into()),
            }
        }
        async fn apply_mic(&self, id: &str) -> Result<MicSummary> {
            match id {
                "lav" => Ok(mic(id)),
                "broken" => bail!("Matrix is gone"),
                _ => Err(RequestError::UnknownMic(id.into()).into()),
            }
        }
    }

    #[async_trait]
    impl ChannelVolumes for Fake {
        fn list_states(&self) -> Vec<ChannelState> {
            vec![ChannelState {
                channel_name: "Music".into(),
                preset_patch: 1,
                endpoint: Endpoint {
                    id: "e".into(),
                    name: "Music (VB)".into(),
                    is_render: true,
                    volume_scalar: 0.4,
                    volume_percent: 40,
                    muted: false,
                },
                gain_db: -10.0,
                muted: true,
            }]
        }
        fn subscribe(&self) -> broadcast::Receiver<ChannelState> {
            broadcast::channel(1).1
        }
        fn channel_names(&self) -> Vec<String> {
            vec!["Music".into(), "Game".into()]
        }
        fn default_channel(&self) -> Option<String> {
            None
        }
        async fn set_level(&self, channel: &str, change: LevelChange) -> Result<()> {
            let volume = change.volume_percent.map(|volume| format!("={volume}"));
            let muted = change.muted.map(|muted| format!(" muted={muted}"));
            match channel {
                "Music" => self.call(
                    [Some(channel.into()), volume, muted]
                        .into_iter()
                        .flatten()
                        .collect(),
                ),
                "Game" => bail!("no endpoint"),
                _ => return Err(RequestError::UnknownChannel(channel.into()).into()),
            }
            Ok(())
        }
        async fn list_apps(&self) -> Result<Vec<AppChannelRoute>> {
            Ok(vec![AppChannelRoute {
                path: "C:/a.exe".into(),
                name: "a".into(),
                started_at: None,
                playing: true,
                channel: None,
                pinned_device: Some("Headset".into()),
                plays_on: vec!["Music".into()],
            }])
        }
        async fn set_app_channel(&self, path: &str, channel: &str) -> Result<()> {
            match channel {
                "Music" => self.call(format!("{path}->{channel}")),
                "Game" => bail!("no endpoint"),
                _ => return Err(RequestError::UnknownChannel(channel.into()).into()),
            }
            Ok(())
        }
        async fn app_icon(&self, path: &str) -> Result<Option<Vec<u8>>> {
            match path {
                "C:/a b.exe" => Ok(Some(b"png".to_vec())),
                "none" => Ok(None),
                _ => bail!("no such file"),
            }
        }
    }

    #[async_trait]
    impl DictationControl for Fake {
        fn status(&self) -> Value {
            json!({"available": true, "enabled": *self.enabled.lock().unwrap()})
        }
        async fn set_enabled(&self, enabled: bool) -> Result<()> {
            *self.enabled.lock().unwrap() = enabled;
            Ok(())
        }
    }

    #[async_trait]
    impl QwenPermission for Fake {
        async fn load_permission(&self) -> Value {
            json!({"allowed": false, "reason": "VRChat runs"})
        }
    }

    impl UpdateChecks for Fake {
        fn status(&self) -> Value {
            json!({"active": true})
        }
        fn request_check(&self, reason: &str) -> bool {
            let mut calls = self.calls.lock().unwrap();
            calls.push(reason.into());
            calls.len() == 1
        }
    }

    struct Api {
        server: ControlServer,
        fake: Arc<Fake>,
        dir: tempfile::TempDir,
    }

    async fn serve(port: u16) -> Result<Api> {
        let dir = tempfile::tempdir()?;
        let fake = Arc::new(Fake::default());
        let wallpapers = WallpaperService::with_apply(dir.path().into(), |_, _, assignments| {
            if assignments[0].monitor_id == "offline" {
                bail!("COM class is unavailable");
            }
            let applied = Applied {
                monitor_id: assignments[0].monitor_id.clone(),
                path: "x.png".into(),
                reused: true,
                width: 2,
                height: 1,
            };
            Ok((vec![applied], vec![]))
        });
        let server = start(ControlDeps {
            config: ControlConfig {
                port,
                ..crate::config::AppConfig::default().control
            },
            data_dir: dir.path().into(),
            modes: fake.clone(),
            channels: fake.clone(),
            dictation: fake.clone(),
            qwen: fake.clone(),
            updater: fake.clone(),
            wallpapers: Arc::new(wallpapers),
            log: Logger::stderr(),
        })
        .await?;
        Ok(Api { server, fake, dir })
    }

    impl Api {
        async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (u16, String) {
            let url = format!("http://{}{path}", self.server.addr());
            let mut request = reqwest::Client::new().request(method, url);
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        }

        async fn check(
            &self,
            method: Method,
            path: &str,
            body: Option<Value>,
            status: u16,
            expected: Value,
        ) {
            let (actual, text) = self.send(method.clone(), path, body).await;
            assert_eq!(actual, status, "{method} {path}: {text}");
            let text: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(text, expected, "{method} {path}");
        }

        async fn get(&self, path: &str, status: u16, expected: Value) {
            self.check(Method::GET, path, None, status, expected).await;
        }

        async fn post(&self, path: &str, body: Option<Value>, status: u16, expected: Value) {
            self.check(Method::POST, path, body, status, expected).await;
        }
    }

    #[tokio::test]
    async fn service_routes() {
        let api = serve(0).await.unwrap();
        let updater = json!({"active": true});
        api.get(
            "/health",
            200,
            json!({"ok": true, "service": "RaphiiWinUtils", "updater": updater}),
        )
        .await;
        for (status, accepted) in [(202, true), (409, false)] {
            let expected = json!({"accepted": accepted, "updater": updater});
            api.post("/update/check", None, status, expected).await;
        }
        assert_eq!(api.fake.calls.lock().unwrap()[0], "control-api");
        api.get(
            "/qwen/load-permission",
            200,
            json!({"allowed": false, "reason": "VRChat runs"}),
        )
        .await;
        api.get(
            "/dictation-mute",
            200,
            json!({"available": true, "enabled": false}),
        )
        .await;
        api.post(
            "/dictation-mute",
            Some(json!({"enabled": true})),
            200,
            json!({"available": true, "enabled": true}),
        )
        .await;
        for path in ["/", "/nope", "/update/check"] {
            let answer = api.send(Method::GET, path, None).await;
            assert_eq!(answer, (404, "NOT_FOUND".into()), "{path}");
        }
    }

    #[tokio::test]
    async fn rejects_bodies_that_are_not_the_expected_json() {
        let api = serve(0).await.unwrap();
        for body in [None, Some(json!({})), Some(json!({"enabled": "true"}))] {
            let (status, _) = api.send(Method::POST, "/dictation-mute", body).await;
            assert_eq!(status, 422);
        }
        let url = format!("http://{}/dictation-mute", api.server.addr());
        for (content_type, body, status) in [
            ("application/json", "{bad", 400),
            ("text/plain", r#"{"enabled":true}"#, 422),
        ] {
            let response = reqwest::Client::new()
                .post(&url)
                .header("content-type", content_type)
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status, "{content_type}");
        }
        assert!(!*api.fake.enabled.lock().unwrap());
    }

    #[tokio::test]
    async fn audio_mode_routes() {
        let api = serve(0).await.unwrap();
        let desk =
            json!({"id": "desk", "name": "Desk", "outputDeviceName": "Speakers", "mic": "lav"});
        let lav = json!({"id": "lav", "name": "Lav", "inputSlot": "WIN2"});
        let listed = |active: Value, mic: Value| json!({"modes": [desk], "active": active, "mics": [lav], "activeMic": mic});
        api.get("/audio/modes", 200, listed(json!(null), json!(null)))
            .await;
        SavedAudioState {
            mode: Some("desk".into()),
            mic: Some("lav".into()),
            ..Default::default()
        }
        .save(api.dir.path())
        .unwrap();
        api.get("/audio/modes", 200, listed(json!("desk"), json!("lav")))
            .await;

        api.post(
            "/audio/modes/desk",
            None,
            200,
            json!({"applied": true, "mode": desk}),
        )
        .await;
        api.post(
            "/audio/mics/lav",
            None,
            200,
            json!({"applied": true, "mic": lav}),
        )
        .await;
        for (path, status, error) in [
            ("/audio/modes/a%20b", 404, "Unknown audio mode: a b"),
            ("/audio/modes/broken", 500, "Failed to apply audio mode"),
            ("/audio/mics/x", 404, "Unknown audio mic: x"),
            ("/audio/mics/broken", 500, "Failed to apply audio mic"),
        ] {
            let expected = json!({"applied": false, "error": error});
            api.post(path, None, status, expected).await;
        }
    }

    #[tokio::test]
    async fn finishes_a_mode_switch_when_the_client_hangs_up() {
        let api = serve(0).await.unwrap();
        let request = reqwest::Client::new()
            .post(format!("http://{}/audio/modes/slow", api.server.addr()))
            .timeout(Duration::from_millis(100));
        assert!(request.send().await.unwrap_err().is_timeout());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(*api.fake.calls.lock().unwrap(), ["slow"]);
    }

    #[tokio::test]
    async fn volume_routes() {
        let api = serve(0).await.unwrap();
        api.get(
            "/audio/volumes",
            200,
            json!({"channels": [{"name": "Music", "volumePercent": 40, "muted": true}]}),
        )
        .await;
        for body in [
            json!({"volumePercent": 5}),
            json!({"volumePercent": "6"}),
            json!({"muted": true}),
            json!({"volumePercent": 7, "muted": false}),
        ] {
            api.post(
                "/audio/volumes/Music",
                Some(body),
                202,
                json!({"accepted": true}),
            )
            .await;
        }
        assert_eq!(
            *api.fake.calls.lock().unwrap(),
            [
                "Music=5",
                "Music=6",
                "Music muted=true",
                "Music=7 muted=false"
            ]
        );
        let range = "Audio volume must be an integer from 0 to 100, received:";
        for (channel, body, status, error) in [
            (
                "Music",
                json!({"volumePercent": 101}),
                400,
                format!("{range} 101"),
            ),
            (
                "Music",
                json!({"volumePercent": 1.5}),
                400,
                format!("{range} 1.5"),
            ),
            ("Music", json!({}), 400, format!("{range} NaN")),
            (
                "No",
                json!({"volumePercent": 500}),
                400,
                "Unknown audio channel: No".into(),
            ),
            (
                "No",
                json!({"volumePercent": 5}),
                400,
                "Unknown audio channel: No".into(),
            ),
            (
                "Game",
                json!({"volumePercent": 5}),
                500,
                "Failed to set audio channel volume".into(),
            ),
        ] {
            let expected = json!({"accepted": false, "error": error});
            api.post(
                &format!("/audio/volumes/{channel}"),
                Some(body),
                status,
                expected,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn volume_websocket() {
        use tokio_tungstenite::tungstenite;

        let api = serve(0).await.unwrap();
        let url = format!("ws://{}/audio/volumes/ws", api.server.addr());
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut ask = async |message: &str| -> Value {
            socket
                .send(tungstenite::Message::text(message))
                .await
                .unwrap();
            let reply = socket.next().await.unwrap().unwrap();
            serde_json::from_str(reply.to_text().unwrap()).unwrap()
        };
        assert_eq!(
            ask(r#"{"channel":"Music","volumePercent":7,"sequence":1}"#).await,
            json!({"type": "volume-applied", "channel": "Music", "volumePercent": 7, "sequence": 1})
        );
        assert_eq!(
            ask(r#"{"channel":"No","volumePercent":7,"sequence":2}"#).await,
            json!({"type": "volume-error", "channel": "No", "sequence": 2,
                "error": "Unknown audio channel: No"})
        );
        assert_eq!(
            ask(r#"{"channel":"Game","volumePercent":7,"sequence":3}"#).await["error"],
            "Failed to set audio channel volume"
        );
        assert_eq!(
            ask(r#"{"channel":"Music","muted":true,"sequence":4}"#).await["type"],
            "volume-applied"
        );
        for invalid in [
            "{bad",
            "{}",
            r#"{"channel":"Music","volumePercent":-1,"sequence":4}"#,
        ] {
            assert_eq!(ask(invalid).await["type"], "validation");
        }
        assert_eq!(
            *api.fake.calls.lock().unwrap(),
            ["Music=7", "Music muted=true"]
        );
    }

    #[tokio::test]
    async fn audio_app_routes() {
        let api = serve(0).await.unwrap();
        api.get(
            "/audio/apps",
            200,
            json!({
                "channels": ["Music", "Game"],
                "defaultChannel": null,
                "apps": [{"path": "C:/a.exe", "name": "a", "playing": true, "channel": null,
                    "pinnedDevice": "Headset", "playsOn": ["Music"]}]
            }),
        )
        .await;
        for (channel, status, expected) in [
            ("Music", 200, json!({"applied": true})),
            (
                "No",
                400,
                json!({"applied": false, "error": "Unknown audio channel: No"}),
            ),
            (
                "Game",
                500,
                json!({"applied": false, "error": "no endpoint"}),
            ),
        ] {
            let body = json!({"path": "a", "channel": channel});
            api.post("/audio/apps/channel", Some(body), status, expected)
                .await;
        }
        let missing = api
            .send(
                Method::POST,
                "/audio/apps/channel",
                Some(json!({"path": "a"})),
            )
            .await;
        assert_eq!(missing.0, 422);

        let url = format!(
            "http://{}/audio/apps/icon?path=C:/a%20b.exe",
            api.server.addr()
        );
        let icon = reqwest::get(url).await.unwrap();
        assert_eq!(icon.headers()["content-type"], "image/png");
        assert_eq!(icon.headers()["cache-control"], "max-age=86400");
        assert_eq!(icon.bytes().await.unwrap(), "png");
        api.get(
            "/audio/apps/icon?path=none",
            404,
            json!({"error": "App has no icon"}),
        )
        .await;
        api.get(
            "/audio/apps/icon?path=bad",
            404,
            json!({"error": "no such file"}),
        )
        .await;
        assert_eq!(api.send(Method::GET, "/audio/apps/icon", None).await.0, 422);
    }

    #[tokio::test]
    async fn wallpaper_routes() {
        let api = serve(0).await.unwrap();
        let base = "/api/wallpaper";
        let upload = async |query: &str, content_type: &str, bytes: Vec<u8>| {
            let url = format!("http://{}{base}/library{query}", api.server.addr());
            let response = reqwest::Client::new()
                .post(url)
                .header("content-type", content_type)
                .body(bytes)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            (status, response.json::<Value>().await.unwrap())
        };
        let raw = "application/octet-stream";
        let large = vec![7; 5_000_000];
        let (status, entry) = upload("?name=a%201.png", raw, large.clone()).await;
        assert_eq!(
            (status, &entry["file"], &entry["sizeBytes"]),
            (200, &json!("a 1.png"), &json!(5_000_000))
        );
        for (query, content_type, bytes, error) in [
            (
                "?name=b.png",
                "image/png",
                vec![1],
                "Expected raw image bytes as the body",
            ),
            ("?name=b.png", raw, vec![], "Uploaded file was empty"),
            ("", raw, vec![1], "File name must be a string"),
            (
                "?name=b.exe",
                raw,
                vec![1],
                "Unsupported wallpaper file type: b.exe",
            ),
        ] {
            let expected = (400, json!({"error": error}));
            assert_eq!(upload(query, content_type, bytes).await, expected);
        }

        let (_, library) = api
            .send(Method::GET, &format!("{base}/library"), None)
            .await;
        let library: Value = serde_json::from_str(&library).unwrap();
        assert_eq!(library["files"][0]["file"], "a 1.png");
        assert!(library["files"][0]["modifiedMs"].is_u64());
        let url = format!("http://{}{base}/library/a%201.png", api.server.addr());
        let image = reqwest::get(url).await.unwrap();
        assert_eq!(image.headers()["content-type"], "image/png");
        assert_eq!(image.headers()["cache-control"], "no-cache");
        assert_eq!(image.bytes().await.unwrap(), large);
        api.get(
            &format!("{base}/library/..%2f..%2fconfig.json"),
            400,
            json!({"error": "Unsupported wallpaper file type: ../../config.json"}),
        )
        .await;
        api.get(
            &format!("{base}/library/gone.png"),
            500,
            json!({"error": "Wallpaper request failed"}),
        )
        .await;

        let hidden = format!("{base}/hidden");
        let body = json!({"monitorIds": ["h", "h", "i"]});
        api.check(
            Method::PUT,
            &hidden,
            Some(body),
            200,
            json!({"hidden": ["h", "i"]}),
        )
        .await;
        api.check(
            Method::PUT,
            &hidden,
            None,
            400,
            json!({"error": "Expected an array of monitor ids"}),
        )
        .await;
        let (status, monitors) = api
            .send(Method::GET, &format!("{base}/monitors"), None)
            .await;
        let monitors: Value = serde_json::from_str(&monitors).unwrap();
        assert_eq!((status, &monitors["hidden"]), (200, &json!(["h", "i"])));
        assert!(monitors["monitors"][0]["width"].is_u64());

        let assignments = |monitor: &str| {
            json!([{"monitorId": monitor, "file": "a 1.png",
                "crop": {"x": 0, "y": 0, "width": 5, "height": 5}}])
        };
        let plan = |monitor: &str| Some(json!({"assignments": assignments(monitor)}));
        let preset = format!("{base}/presets/My%20one");
        api.check(
            Method::PUT,
            &preset,
            plan("m"),
            200,
            json!({"preset": "My one"}),
        )
        .await;
        api.get(
            &format!("{base}/presets"),
            200,
            json!({"presets": {"My one": assignments("m")}}),
        )
        .await;
        let empty = json!({"error": "Expected a non-empty assignments array"});
        api.check(Method::PUT, &preset, None, 400, empty.clone())
            .await;

        let apply = format!("{base}/apply");
        api.post(&apply, None, 400, empty).await;
        api.post(
            &apply,
            plan("h"),
            400,
            json!({"error": "Every assignment targets a hidden monitor"}),
        )
        .await;
        api.post(
            &apply,
            plan("offline"),
            502,
            json!({"error": "COM class is unavailable"}),
        )
        .await;
        let current = format!("{base}/current");
        api.get(&current, 200, json!({"assignments": []})).await;
        api.post(
            &apply,
            plan("m"),
            200,
            json!({"applied": [{"monitorId": "m", "path": "x.png", "reused": true, "width": 2, "height": 1}],
                "errors": [], "skipped": []}),
        )
        .await;
        api.get(&current, 200, json!({"assignments": assignments("m")}))
            .await;

        let image = format!("{base}/library/a%201.png");
        api.check(
            Method::DELETE,
            &image,
            None,
            200,
            json!({"file": "a 1.png"}),
        )
        .await;
        api.check(
            Method::DELETE,
            &image,
            None,
            400,
            json!({"error": "Library file not found: a 1.png"}),
        )
        .await;
    }

    #[tokio::test]
    async fn waits_for_the_previous_process_to_free_the_port() {
        let taken = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = taken.local_addr().unwrap().port();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(taken);
        });
        let api = serve(port).await.unwrap();
        assert_eq!(api.server.addr().port(), port);
        assert_eq!(api.send(Method::GET, "/health", None).await.0, 200);
        api.server.stop().await;
        TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    }
}
