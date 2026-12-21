//! Discord's local RPC: reads and sets the microphone mute of the running Discord client.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    time::{Instant, timeout},
};

use crate::{config::DiscordConfig, logger::Logger, types::write_atomic};

const PIPE_PREFIX: &str = r"\\.\pipe\discord-ipc-";
const PIPE_COUNT: u32 = 10;
const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";
const REDIRECT_URI: &str = "http://localhost";
const SCOPES: [&str; 3] = ["rpc", "rpc.voice.read", "rpc.voice.write"];
const TIMEOUT: Duration = Duration::from_secs(10);
/// A dismissed consent prompt must not come back on every reconnect.
const AUTHORIZE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Frame {
    evt: Option<String>,
    nonce: Option<String>,
    data: Value,
}

fn encode_frame(op: u32, payload: &Value) -> Vec<u8> {
    let body = payload.to_string();
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend(op.to_le_bytes());
    frame.extend((body.len() as u32).to_le_bytes());
    frame.extend(body.as_bytes());
    frame
}

/// Removes the first whole frame from `buffer`; `None` while it is still incomplete.
fn take_frame(buffer: &mut Vec<u8>) -> Result<Option<Frame>> {
    let Some(header) = buffer.first_chunk::<8>() else {
        return Ok(None);
    };
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if buffer.len() - 8 < length {
        return Ok(None);
    }
    let frame = serde_json::from_slice(&buffer[8..8 + length])?;
    buffer.drain(..8 + length);
    Ok(Some(frame))
}

struct Connection {
    pipe: NamedPipeClient,
    buffer: Vec<u8>,
}

impl Connection {
    /// Connects to the first Discord pipe that exists and completes the handshake.
    async fn open(pipe_prefix: &str, client_id: &str) -> Result<Self> {
        let pipe = (0..PIPE_COUNT)
            .find_map(|index| {
                ClientOptions::new()
                    .open(format!("{pipe_prefix}{index}"))
                    .ok()
            })
            .context("No Discord IPC pipe answered; Discord is probably not running")?;
        let mut connection = Self {
            pipe,
            buffer: Vec::new(),
        };
        let hello = encode_frame(OP_HANDSHAKE, &json!({"v": 1, "client_id": client_id}));
        connection.pipe.write_all(&hello).await?;
        let ready = async {
            while connection.next_frame().await?.evt.as_deref() != Some("READY") {}
            anyhow::Ok(())
        };
        timeout(TIMEOUT, ready)
            .await
            .context("Discord handshake timed out")??;
        Ok(connection)
    }

    /// Loses nothing when it is cancelled.
    async fn next_frame(&mut self) -> Result<Frame> {
        loop {
            if let Some(frame) = take_frame(&mut self.buffer)? {
                return Ok(frame);
            }
            if self.pipe.read_buf(&mut self.buffer).await? == 0 {
                bail!("Discord IPC connection closed");
            }
        }
    }

    async fn call(&mut self, command: &str, args: Value) -> Result<Frame> {
        let nonce = uuid::Uuid::new_v4().to_string();
        let request = json!({"cmd": command, "args": args, "nonce": nonce});
        self.pipe
            .write_all(&encode_frame(OP_FRAME, &request))
            .await?;
        loop {
            let frame = self.next_frame().await?;
            if frame.nonce.as_ref() == Some(&nonce) {
                return Ok(frame);
            }
        }
    }
}

/// The user has to accept Discord's consent prompt before this works again.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AuthorizationRequired(String);

#[derive(Default, Deserialize)]
#[serde(default)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

pub struct DiscordVoice {
    config: DiscordConfig,
    log: Logger,
    token_path: PathBuf,
    pipe_prefix: String,
    token_url: String,
    http: reqwest::Client,
    connection: Option<Connection>,
    authenticated: bool,
    last_authorize: Option<Instant>,
}

impl DiscordVoice {
    pub fn new(config: DiscordConfig, data_dir: PathBuf, log: &Logger) -> Self {
        Self {
            config,
            log: log.child("discord"),
            token_path: data_dir.join("discord-tokens.json"),
            pipe_prefix: PIPE_PREFIX.into(),
            token_url: TOKEN_URL.into(),
            http: reqwest::Client::new(),
            connection: None,
            authenticated: false,
            last_authorize: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.authenticated
    }

    /// Connects with the stored refresh token. Without a usable one Discord shows its consent
    /// prompt, which only works while the user is at the machine.
    pub async fn connect(&mut self) -> Result<()> {
        if self.authenticated {
            return Ok(());
        }
        let Some(refresh_token) = self.load_refresh_token()? else {
            return self.authorize().await;
        };
        self.open().await?;
        let grant = [
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
        ];
        match self.request_access_token(&grant).await {
            Ok(token) => self.authenticate(&token).await,
            Err(error) if error.is::<AuthorizationRequired>() => {
                self.log.warn(
                    "Stored Discord token no longer works; asking for consent again",
                    json!({"error": error.to_string()}),
                );
                self.authorize().await
            }
            Err(error) => Err(error),
        }
    }

    async fn authorize(&mut self) -> Result<()> {
        if let Some(waited) = self.last_authorize.map(|at| at.elapsed())
            && waited < AUTHORIZE_COOLDOWN
        {
            let left = (AUTHORIZE_COOLDOWN - waited).as_secs();
            bail!(AuthorizationRequired(format!(
                "Waiting {left}s before asking for Discord consent again"
            )));
        }
        self.open().await?;
        self.last_authorize = Some(Instant::now());
        self.log.info(
            "Requesting Discord authorization; accept the prompt in Discord",
            Value::Null,
        );
        let args = json!({"client_id": self.config.client_id, "scopes": SCOPES});
        let authorized = self.call("AUTHORIZE", args).await?;
        let code = authorized["code"]
            .as_str()
            .context("Discord authorization returned no code")?;
        let grant = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
        ];
        let token = self.request_access_token(&grant).await?;
        self.authenticate(&token).await
    }

    async fn authenticate(&mut self, access_token: &str) -> Result<()> {
        self.call("AUTHENTICATE", json!({"access_token": access_token}))
            .await?;
        self.authenticated = true;
        self.log.info("Discord RPC authenticated", Value::Null);
        Ok(())
    }

    /// False while the user sits in no voice channel, so there is nothing to mute.
    pub async fn is_in_voice_channel(&mut self) -> Result<bool> {
        let channel = self.call("GET_SELECTED_VOICE_CHANNEL", json!({})).await?;
        Ok(!channel.is_null())
    }

    pub async fn is_muted(&mut self) -> Result<bool> {
        let settings = self.call("GET_VOICE_SETTINGS", json!({})).await?;
        Ok(settings["mute"].as_bool().unwrap_or(false))
    }

    pub async fn set_mute(&mut self, mute: bool) -> Result<()> {
        self.call("SET_VOICE_SETTINGS", json!({"mute": mute}))
            .await?;
        Ok(())
    }

    /// Returns when Discord closes the connection. Safe to cancel.
    pub async fn closed(&mut self) {
        match &mut self.connection {
            Some(connection) => while connection.next_frame().await.is_ok() {},
            None => std::future::pending().await,
        }
        self.disconnected();
    }

    fn disconnected(&mut self) {
        self.connection = None;
        self.authenticated = false;
        self.log.warn("Discord RPC connection closed", Value::Null);
    }

    async fn open(&mut self) -> Result<()> {
        if self.connection.is_none() {
            let connection = Connection::open(&self.pipe_prefix, &self.config.client_id).await?;
            self.connection = Some(connection);
        }
        Ok(())
    }

    /// The `data` of Discord's answer.
    async fn call(&mut self, command: &str, args: Value) -> Result<Value> {
        let connection = self
            .connection
            .as_mut()
            .with_context(|| format!("{command} failed: Discord RPC is not connected"))?;
        let frame = match timeout(TIMEOUT, connection.call(command, args)).await {
            Err(_) => bail!("{command} timed out"),
            Ok(Err(error)) => {
                self.disconnected();
                return Err(error.context(format!("{command} failed")));
            }
            Ok(Ok(frame)) => frame,
        };
        if frame.evt.as_deref() == Some("ERROR") {
            bail!(
                "{command} rejected: {} {}",
                frame.data["code"],
                frame.data["message"]
            );
        }
        Ok(frame.data)
    }

    /// Also stores the refresh token that comes with it.
    async fn request_access_token(&self, grant: &[(&str, &str)]) -> Result<String> {
        let client = [
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", &self.config.client_secret),
        ];
        let response = self
            .http
            .post(&self.token_url)
            .timeout(TIMEOUT)
            .form(&[&client, grant].concat())
            .send()
            .await?;
        let status = response.status();
        let tokens: TokenResponse = response.json().await?;
        let Some(access_token) = tokens.access_token.filter(|_| status.is_success()) else {
            let reason = tokens
                .error_description
                .or(tokens.error)
                .unwrap_or_else(|| format!("HTTP {status}"));
            if grant.contains(&("grant_type", "refresh_token")) {
                bail!(AuthorizationRequired(format!(
                    "Discord token refresh failed: {reason}"
                )));
            }
            bail!("Discord token request failed: {reason}");
        };
        if let Some(refresh_token) = tokens.refresh_token {
            let stored = json!({"refreshToken": refresh_token});
            write_atomic(&self.token_path, format!("{stored}\n"))?;
        }
        Ok(access_token)
    }

    fn load_refresh_token(&self) -> Result<Option<String>> {
        if !self.token_path.exists() {
            return Ok(None);
        }
        let stored: Value = serde_json::from_slice(&std::fs::read(&self.token_path)?)
            .context("Invalid discord-tokens.json")?;
        Ok(stored["refreshToken"].as_str().map(Into::into))
    }
}

/// A Discord client and token endpoint inside the test process.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use axum::{Form, Json, Router, extract::State, http::StatusCode, routing::post};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    use super::*;

    #[derive(Default)]
    pub struct Account {
        pub in_voice: bool,
        pub muted: bool,
        /// Commands received, with every `SET_VOICE_SETTINGS` as its mute value.
        pub calls: Vec<String>,
        pub refresh_token: String,
    }

    pub struct FakeDiscord {
        pub account: Arc<Mutex<Account>>,
        pub dir: tempfile::TempDir,
        pipe_prefix: String,
        token_url: String,
        pipe: tokio::task::JoinHandle<()>,
    }

    impl FakeDiscord {
        /// `stored_token` is what `discord-tokens.json` holds; the endpoint accepts "good".
        pub async fn start(in_voice: bool, stored_token: Option<&str>) -> Self {
            let account = Arc::new(Mutex::new(Account {
                in_voice,
                refresh_token: "good".into(),
                ..Default::default()
            }));
            let dir = tempfile::tempdir().unwrap();
            if let Some(token) = stored_token {
                let stored = json!({"refreshToken": token}).to_string();
                std::fs::write(dir.path().join("discord-tokens.json"), stored).unwrap();
            }

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let token_url = format!("http://{}/token", listener.local_addr().unwrap());
            let app = Router::new()
                .route("/token", post(token))
                .with_state(account.clone());
            tokio::spawn(async move { axum::serve(listener, app).await });

            let pipe_prefix = format!(r"\\.\pipe\rwu-test-{}-", uuid::Uuid::new_v4());
            // Not the first name a client tries.
            let name = format!("{pipe_prefix}1");
            let mut server = ServerOptions::new().create(&name).unwrap();
            let state = account.clone();
            let pipe = tokio::spawn(async move {
                loop {
                    server.connect().await.unwrap();
                    let _ = serve_client(&mut server, &state).await;
                    server = ServerOptions::new().create(&name).unwrap();
                }
            });
            Self {
                account,
                dir,
                pipe_prefix,
                token_url,
                pipe,
            }
        }

        pub fn client(&self) -> DiscordVoice {
            let config = DiscordConfig {
                client_id: "id".into(),
                client_secret: "secret".into(),
            };
            let mut client = DiscordVoice::new(config, self.dir.path().into(), &Logger::stderr());
            client.pipe_prefix.clone_from(&self.pipe_prefix);
            client.token_url.clone_from(&self.token_url);
            client
        }

        pub fn calls(&self) -> Vec<String> {
            self.account.lock().unwrap().calls.clone()
        }

        pub fn mutes(&self) -> Vec<bool> {
            let calls = self.calls();
            calls.iter().filter_map(|call| call.parse().ok()).collect()
        }

        pub fn quit(&self) {
            self.pipe.abort();
        }
    }

    async fn token(
        State(account): State<Arc<Mutex<Account>>>,
        Form(form): Form<std::collections::HashMap<String, String>>,
    ) -> (StatusCode, Json<Value>) {
        assert_eq!(
            (&*form["client_id"], &*form["client_secret"]),
            ("id", "secret")
        );
        let mut account = account.lock().unwrap();
        let known = match &*form["grant_type"] {
            "refresh_token" => form["refresh_token"] == account.refresh_token,
            _ => form["code"] == "consent" && form["redirect_uri"] == REDIRECT_URI,
        };
        if !known {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            );
        }
        account.refresh_token = "rotated".into();
        let tokens = json!({"access_token": "access", "refresh_token": "rotated"});
        (StatusCode::OK, Json(tokens))
    }

    async fn serve_client(pipe: &mut NamedPipeServer, state: &Mutex<Account>) -> Result<()> {
        let mut buffer = Vec::new();
        loop {
            let Some(length) = buffer
                .get(4..8)
                .map(|length| u32::from_le_bytes(length.try_into().unwrap()) as usize)
                .filter(|length| buffer.len() >= 8 + length)
            else {
                if pipe.read_buf(&mut buffer).await? == 0 {
                    return Ok(());
                }
                continue;
            };
            let handshake = buffer[0] == OP_HANDSHAKE as u8;
            let request: Value = serde_json::from_slice(&buffer[8..8 + length])?;
            buffer.drain(..8 + length);
            let reply = if handshake {
                assert_eq!(request, json!({"v": 1, "client_id": "id"}));
                json!({"cmd": "DISPATCH", "evt": "READY", "data": {}})
            } else {
                answer(&request, &mut state.lock().unwrap())
            };
            // An event nobody asked for comes before every answer.
            let event = json!({"cmd": "DISPATCH", "evt": "OTHER", "nonce": null});
            pipe.write_all(&encode_frame(OP_FRAME, &event)).await?;
            pipe.write_all(&encode_frame(OP_FRAME, &reply)).await?;
        }
    }

    fn answer(request: &Value, account: &mut Account) -> Value {
        let command = request["cmd"].as_str().unwrap();
        let args = &request["args"];
        let mut call = command.to_owned();
        let data = match command {
            "AUTHORIZE" => json!({"code": "consent"}),
            "AUTHENTICATE" if args["access_token"] != "access" => {
                return json!({"evt": "ERROR", "nonce": request["nonce"],
                    "data": {"code": 4009, "message": "Invalid token"}});
            }
            "GET_SELECTED_VOICE_CHANNEL" if account.in_voice => json!({"id": "1"}),
            "GET_VOICE_SETTINGS" => json!({"mute": account.muted}),
            "SET_VOICE_SETTINGS" => {
                account.muted = args["mute"].as_bool().unwrap();
                call = account.muted.to_string();
                json!({"mute": account.muted})
            }
            _ => Value::Null,
        };
        account.calls.push(call);
        json!({"cmd": command, "nonce": request["nonce"], "data": data})
    }
}

#[cfg(test)]
mod tests {
    use super::{fake::FakeDiscord, *};

    #[test]
    fn writes_the_opcode_and_length_as_little_endian_header() {
        let frame = encode_frame(OP_FRAME, &json!({"cmd": "GET_VOICE_SETTINGS"}));
        assert_eq!(frame[..4], [1, 0, 0, 0]);
        assert_eq!(frame[4..8], (frame.len() as u32 - 8).to_le_bytes());
    }

    #[test]
    fn decodes_several_frames_from_one_chunk() {
        let mut buffer = encode_frame(OP_FRAME, &json!({"cmd": "A", "nonce": "one"}));
        buffer.extend(encode_frame(
            OP_FRAME,
            &json!({"evt": "VOICE_SETTINGS_UPDATE", "data": {"mute": true}}),
        ));
        let first = take_frame(&mut buffer).unwrap().unwrap();
        assert_eq!(first.nonce.as_deref(), Some("one"));
        let second = take_frame(&mut buffer).unwrap().unwrap();
        assert_eq!(second.data, json!({"mute": true}));
        assert!(buffer.is_empty());
        assert_eq!(take_frame(&mut buffer).unwrap(), None);
    }

    #[test]
    fn keeps_a_partial_frame_until_the_rest_arrives() {
        let complete = encode_frame(OP_FRAME, &json!({"cmd": "AUTHENTICATE", "nonce": "two"}));
        for split in [3, 8, complete.len() - 4] {
            let mut buffer = complete[..split].to_vec();
            assert_eq!(take_frame(&mut buffer).unwrap(), None);
            assert_eq!(buffer.len(), split);
            buffer.extend(&complete[split..]);
            let frame = take_frame(&mut buffer).unwrap().unwrap();
            assert_eq!(frame.nonce.as_deref(), Some("two"));
            assert!(buffer.is_empty());
        }
    }

    fn stored(fake: &FakeDiscord) -> Value {
        let text = std::fs::read(fake.dir.path().join("discord-tokens.json")).unwrap();
        serde_json::from_slice(&text).unwrap()
    }

    #[tokio::test]
    async fn connects_with_the_stored_token_and_controls_the_mute() {
        let fake = FakeDiscord::start(true, Some("good")).await;
        let mut client = fake.client();
        client.connect().await.unwrap();
        assert!(client.is_ready());
        assert_eq!(fake.calls(), ["AUTHENTICATE"]);
        assert_eq!(stored(&fake), json!({"refreshToken": "rotated"}));

        assert!(client.is_in_voice_channel().await.unwrap());
        assert!(!client.is_muted().await.unwrap());
        client.set_mute(true).await.unwrap();
        assert!(client.is_muted().await.unwrap());
        fake.account.lock().unwrap().in_voice = false;
        assert!(!client.is_in_voice_channel().await.unwrap());

        fake.quit();
        client.closed().await;
        assert!(!client.is_ready());
        assert!(client.set_mute(false).await.is_err());
    }

    #[tokio::test]
    async fn asks_for_consent_without_a_usable_token() {
        for token in [None, Some("revoked")] {
            let fake = FakeDiscord::start(true, token).await;
            let mut client = fake.client();
            client.connect().await.unwrap();
            assert_eq!(fake.calls(), ["AUTHORIZE", "AUTHENTICATE"]);
            assert_eq!(stored(&fake), json!({"refreshToken": "rotated"}));
        }
    }

    #[tokio::test]
    async fn does_not_repeat_the_consent_prompt_on_every_reconnect() {
        let fake = FakeDiscord::start(true, None).await;
        let mut client = fake.client();
        client.last_authorize = Some(Instant::now());
        let error = client.connect().await.unwrap_err();
        assert!(error.is::<AuthorizationRequired>());
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn fails_when_discord_does_not_run() {
        let fake = FakeDiscord::start(true, Some("good")).await;
        let mut client = fake.client();
        client.pipe_prefix.push_str("absent-");
        assert!(client.connect().await.is_err());
        assert_eq!(stored(&fake), json!({"refreshToken": "good"}));
    }
}
