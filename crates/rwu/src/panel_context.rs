//! The kipfel desk panel's context socket: pushes which app holds the foreground, and accepts
//! commands that press that app's hotkeys.
//!
//! It is reachable from the LAN, unlike the control API, so every connection must present the
//! shared token.

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};
use tokio_util::sync::CancellationToken;

use crate::{
    config::PanelContextConfig,
    logger::Logger,
    types::Foreground,
    win::foreground::{ForegroundWatcher, send_hotkey},
};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum PanelMessage {
    Command { app: String, command: String },
}

/// Stops on drop.
pub struct PanelContextServer {
    addr: Option<SocketAddr>,
    cancel: CancellationToken,
}

struct Panel {
    config: PanelContextConfig,
    foreground: watch::Receiver<Foreground>,
    cancel: CancellationToken,
    log: Logger,
}

impl PanelContextServer {
    /// Does not listen, and only logs why, when it is disabled or has no token.
    pub async fn start(config: PanelContextConfig, log: &Logger) -> Result<Self> {
        let server_log = log.child("panel-context");
        if !config.enabled {
            server_log.info("Panel context disabled", Value::Null);
        } else if config.token.is_empty() {
            server_log.error(
                "Panel context has no token; refusing to listen",
                Value::Null,
            );
        } else {
            let (watcher, foreground) = ForegroundWatcher::start(log)?;
            return Self::serve(config, foreground, watcher, server_log).await;
        }
        Ok(Self {
            addr: None,
            cancel: CancellationToken::new(),
        })
    }

    /// Keeps `watcher` alive for as long as the server runs.
    async fn serve(
        config: PanelContextConfig,
        foreground: watch::Receiver<Foreground>,
        watcher: impl Send + 'static,
        log: Logger,
    ) -> Result<Self> {
        let (host, port) = (config.host.clone(), config.port);
        let listener = TcpListener::bind((host.as_str(), port))
            .await
            .with_context(|| format!("Panel context could not listen on {host}:{port}"))?;
        let addr = listener.local_addr()?;
        log.info(
            "Panel context listening",
            json!({"host": host, "port": addr.port()}),
        );
        let cancel = CancellationToken::new();
        let panel = Arc::new(Panel {
            config,
            foreground,
            cancel: cancel.clone(),
            log,
        });
        let app = Router::new()
            .route("/panel/ws", any(connect))
            .with_state(panel);
        let stop = cancel.clone();
        tokio::spawn(async move {
            let _watcher = watcher;
            let _ = stop
                .run_until_cancelled(async { axum::serve(listener, app).await })
                .await;
        });
        Ok(Self {
            addr: Some(addr),
            cancel,
        })
    }

    /// `None` when it does not listen.
    pub fn addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for PanelContextServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn connect(
    State(panel): State<Arc<Panel>>,
    Query(query): Query<HashMap<String, String>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let token = query.get("token").map_or("", String::as_str);
    if !token_matches(&panel.config.token, token) {
        panel
            .log
            .warn("Rejected a panel socket with a bad token", Value::Null);
        return StatusCode::UNAUTHORIZED.into_response();
    }
    upgrade.on_upgrade(move |socket| async move {
        panel.log.info("Panel connected", Value::Null);
        let cancel = panel.cancel.clone();
        let _ = cancel.run_until_cancelled(run_socket(&panel, socket)).await;
    })
}

/// Compares every byte, so the time taken does not tell how much of a guess was right.
fn token_matches(expected: &str, given: &str) -> bool {
    let difference = expected
        .bytes()
        .zip(given.bytes())
        .fold(0, |difference, (a, b)| difference | (a ^ b));
    !expected.is_empty() && expected.len() == given.len() && difference == 0
}

async fn run_socket(panel: &Panel, mut socket: WebSocket) -> Result<()> {
    let mut foreground = panel.foreground.clone();
    let mut sent = None;
    loop {
        let context = context(&panel.config, &foreground.borrow_and_update());
        if sent.as_ref() != Some(&context) {
            socket.send(Message::text(context.to_string())).await?;
            sent = Some(context);
        }
        tokio::select! {
            changed = foreground.changed() => changed?,
            message = socket.recv() => match message {
                None => return Ok(()),
                Some(message) => {
                    if let Message::Text(text) = message? {
                        let current = foreground.borrow().clone();
                        match serde_json::from_str(&text) {
                            Ok(message) => {
                                apply(panel, &current, message, send_hotkey);
                            }
                            Err(_) => panel.log.warn("Ignoring an invalid panel message", Value::Null),
                        }
                    }
                }
            },
        }
    }
}

/// What the panel renders its context card from. Its clients expect the `photoshop` key.
fn context(config: &PanelContextConfig, foreground: &Foreground) -> Value {
    let app = foreground
        .process
        .as_ref()
        .and_then(|process| config.apps.get(process))
        .filter(|app| !app.is_empty());
    let title = app.and(foreground.title.as_ref());
    json!({"type": "context", "app": app, "title": title, "photoshop": null})
}

/// False when the command was dropped.
fn apply(
    panel: &Panel,
    foreground: &Foreground,
    PanelMessage::Command { app, command }: PanelMessage,
    press: impl FnOnce(&str) -> Result<()>,
) -> bool {
    let details = json!({"app": app, "command": command});
    // The panel can still show the card of an app that lost focus. Its hotkey would land in
    // whatever took over.
    if context(&panel.config, foreground)["app"] != app {
        panel
            .log
            .warn("Command dropped: app is not focused", details);
        return false;
    }
    let hotkey = panel.config.hotkeys.get(&format!("{app}.{command}"));
    let Some(keys) = hotkey.filter(|keys| !keys.is_empty()) else {
        panel
            .log
            .warn("Command dropped: no hotkey configured", details);
        return false;
    };
    if let Err(error) = press(keys) {
        panel
            .log
            .warn("Hotkey failed", json!({"error": error.to_string()}));
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Error, Message as ClientMessage},
    };

    use super::*;

    fn config() -> PanelContextConfig {
        PanelContextConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 0,
            token: "secret".into(),
            apps: [("paint".into(), "painter".into())].into(),
            hotkeys: [
                ("painter.undo".into(), "ctrl+z".into()),
                ("painter.unbound".into(), "".into()),
            ]
            .into(),
        }
    }

    fn window(process: &str, title: &str) -> Foreground {
        Foreground {
            process: Some(process.into()),
            title: Some(title.into()),
            pid: 9,
        }
    }

    fn press(foreground: &Foreground, app: &str, command: &str) -> (bool, Option<String>) {
        let panel = Panel {
            config: config(),
            foreground: watch::channel(Foreground::default()).1,
            cancel: CancellationToken::new(),
            log: Logger::stderr(),
        };
        let message = PanelMessage::Command {
            app: app.into(),
            command: command.into(),
        };
        let mut sent = None;
        let applied = apply(&panel, foreground, message, |keys| {
            sent = Some(keys.to_owned());
            Ok(())
        });
        (applied, sent)
    }

    #[test]
    fn only_a_mapped_process_produces_a_context() {
        let empty = json!({"type": "context", "app": null, "title": null, "photoshop": null});
        assert_eq!(context(&config(), &Foreground::default()), empty);
        assert_eq!(context(&config(), &window("chrome", "a.png")), empty);
        assert_eq!(
            context(&config(), &window("paint", "a.png")),
            json!({"type": "context", "app": "painter", "title": "a.png", "photoshop": null})
        );
    }

    #[test]
    fn a_hotkey_is_pressed_only_while_its_app_is_focused() {
        let focused = window("paint", "a.png");
        assert_eq!(
            press(&Foreground::default(), "painter", "undo"),
            (false, None)
        );
        assert_eq!(
            press(&focused, "painter", "undo"),
            (true, Some("ctrl+z".into()))
        );
        assert_eq!(press(&focused, "other", "undo"), (false, None));
    }

    #[test]
    fn an_unbound_command_presses_nothing() {
        let focused = window("paint", "a.png");
        for command in ["flipCanvas", "unbound", "setBrushSize"] {
            assert_eq!(press(&focused, "painter", command), (false, None));
        }
    }

    #[test]
    fn compares_tokens() {
        assert!(token_matches("secret", "secret"));
        for (expected, given) in [
            ("secret", "secreT"),
            ("secret", "secre"),
            ("secret", "secrets"),
            ("secret", ""),
            ("", ""),
        ] {
            assert!(!token_matches(expected, given), "{expected} {given}");
        }
    }

    #[tokio::test]
    async fn does_not_listen_without_a_token() {
        let config = PanelContextConfig {
            token: "".into(),
            ..config()
        };
        let server = PanelContextServer::start(config, &Logger::stderr())
            .await
            .unwrap();
        assert_eq!(server.addr(), None);
    }

    #[tokio::test]
    async fn pushes_the_context_to_authorized_sockets() {
        let (foreground, receiver) = watch::channel(window("paint", "a.png"));
        let server = PanelContextServer::serve(config(), receiver, (), Logger::stderr())
            .await
            .unwrap();
        let url = format!("ws://{}/panel/ws", server.addr().unwrap());

        for query in ["", "?token=", "?token=wrong", "?token=secre"] {
            match connect_async(format!("{url}{query}")).await {
                Err(Error::Http(response)) => assert_eq!(response.status(), 401),
                other => panic!("{query}: {other:?}"),
            }
        }

        let (mut socket, _) = connect_async(format!("{url}?token=secret")).await.unwrap();
        let first = socket.next().await.unwrap().unwrap();
        let first: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(
            (&first["app"], &first["title"]),
            (&json!("painter"), &json!("a.png"))
        );

        // Neither an invalid nor an unbound command ends the socket.
        for text in [
            "nonsense",
            r#"{"type":"other"}"#,
            r#"{"type":"command","app":"painter","command":"setBrushSize","value":20}"#,
        ] {
            socket.send(ClientMessage::text(text)).await.unwrap();
        }
        foreground.send(window("chrome", "b")).unwrap();
        let second = socket.next().await.unwrap().unwrap();
        let second: Value = serde_json::from_str(second.to_text().unwrap()).unwrap();
        assert_eq!(second["app"], Value::Null);

        server.stop();
        assert!(!matches!(
            socket.next().await,
            Some(Ok(ClientMessage::Text(_)))
        ));
    }
}
