//! Client for `etcher-helper` (and Etcher's own Node sidecar: same protocol).
//!
//! Mirrors the GUI side of Etcher (`lib/gui/app/modules/api.ts`): spawn the
//! helper (optionally with elevated privileges), connect over WebSocket,
//! exchange `ready`, then send a `heartbeat` every second so the helper
//! doesn't time out.

use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message as WsMessage, WebSocket};

pub mod elevate;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("couldn't start the helper: {0}")]
    Spawn(#[source] io::Error),
    #[error("authorization was cancelled or the password was wrong")]
    ElevationCancelled,
    #[error("elevation failed: {0}")]
    Elevation(String),
    #[error("couldn't connect to the helper at {addr}: {message}")]
    Connect { addr: String, message: String },
    #[error("the helper closed the connection")]
    Closed,
    #[error("websocket error: {0}")]
    WebSocket(String),
    #[error("invalid message from helper: {0}")]
    Protocol(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A `{type, payload}` message from the helper.
#[derive(Debug, Clone)]
pub struct Message {
    pub kind: String,
    pub payload: Value,
}

impl Message {
    /// `drives`, `sourceMetadata` carry their JSON as a *string*; decode it.
    pub fn payload_json(&self) -> Value {
        match &self.payload {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            v => v.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpawnOptions {
    pub address: String,
    pub port: u16,
    /// `ETCHER_TERMINATE_TIMEOUT` in ms (0 disables).
    pub terminate_timeout_ms: u64,
    /// Shared secret the helper will require as the URL path.
    pub token: Option<String>,
    /// Ask for administrator rights (password prompt).
    pub privileged: bool,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            address: "127.0.0.1".into(),
            port: 3434,
            terminate_timeout_ms: 10_000,
            token: None,
            privileged: false,
        }
    }
}

impl SpawnOptions {
    fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("ETCHER_SERVER_ADDRESS".to_string(), self.address.clone()),
            ("ETCHER_SERVER_PORT".to_string(), self.port.to_string()),
            (
                "ETCHER_TERMINATE_TIMEOUT".to_string(),
                self.terminate_timeout_ms.to_string(),
            ),
        ];
        if let Some(t) = &self.token {
            env.push(("ETCHER_RS_TOKEN".to_string(), t.clone()));
        }
        env
    }
}

/// Handle on a spawned helper. For privileged spawns the process belongs to
/// root, so `child` may be the elevation tool or nothing at all.
pub struct Spawned {
    pub child: Option<Child>,
}

/// The helper exits by itself after one job; wait for it (on a background
/// thread, so dropping never blocks) so it doesn't linger as a zombie.
/// Take `child` out first to manage the process yourself.
impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// Start the helper executable.
pub fn spawn(exe: &Path, opts: &SpawnOptions) -> Result<Spawned> {
    if opts.privileged {
        return elevate::spawn_elevated(exe, &opts.env());
    }
    let child = Command::new(exe)
        .envs(opts.env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(Error::Spawn)?;
    Ok(Spawned { child: Some(child) })
}

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub token: Option<String>,
    /// Sent as the `Origin` header (tests use it to check rejection).
    pub origin: Option<String>,
    /// Etcher retries 10 times, 1 s apart, while the helper starts.
    pub attempts: u32,
    pub retry_delay: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            token: None,
            origin: None,
            attempts: 10,
            retry_delay: Duration::from_secs(1),
        }
    }
}

/// A connected, `ready` session with the helper.
pub struct Client {
    ws: WebSocket<TcpStream>,
    last_heartbeat: Instant,
    heartbeats: bool,
}

impl Client {
    /// Connect (retrying while the helper starts) and complete the `ready`
    /// exchange.
    pub fn connect(address: &str, port: u16, opts: &ConnectOptions) -> Result<Client> {
        let url = format!(
            "ws://{address}:{port}/{}",
            opts.token.as_deref().unwrap_or("")
        );
        let addr = format!("{address}:{port}");
        let mut last_err = String::new();
        for attempt in 0..opts.attempts.max(1) {
            if attempt > 0 {
                thread::sleep(opts.retry_delay);
            }
            let stream = match TcpStream::connect(&addr) {
                Ok(s) => s,
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };
            let mut req = url
                .as_str()
                .into_client_request()
                .map_err(|e| Error::Connect {
                    addr: addr.clone(),
                    message: e.to_string(),
                })?;
            if let Some(origin) = &opts.origin {
                req.headers_mut().insert(
                    "Origin",
                    origin
                        .parse()
                        .map_err(|_| Error::Protocol("bad origin".into()))?,
                );
            }
            let (ws, _) = tungstenite::client(req, stream).map_err(|e| Error::Connect {
                addr: addr.clone(),
                message: e.to_string(),
            })?;
            let mut client = Client {
                ws,
                last_heartbeat: Instant::now(),
                heartbeats: false,
            };
            client
                .ws
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(50)))
                .map_err(|e| Error::WebSocket(e.to_string()))?;
            client.send("ready", json!({}))?;
            client.wait_for("ready", Duration::from_secs(10))?;
            client.heartbeats = true; // Etcher starts heartbeats after `ready`
            return Ok(client);
        }
        Err(Error::Connect {
            addr,
            message: last_err,
        })
    }

    /// Connect to a helper started with [`spawn`]. Keeps retrying while the
    /// helper starts (and, for privileged spawns, while the user types their
    /// password), but fails as soon as the launcher (`sudo` / `pkexec` / the
    /// helper itself) exits, or after `timeout`.
    pub fn connect_spawned(
        address: &str,
        port: u16,
        opts: &ConnectOptions,
        spawned: &mut Spawned,
        timeout: Duration,
    ) -> Result<Client> {
        let deadline = Instant::now() + timeout;
        let once = ConnectOptions {
            attempts: 1,
            ..opts.clone()
        };
        loop {
            match Client::connect(address, port, &once) {
                Ok(c) => return Ok(c),
                Err(Error::Connect { .. }) => {}
                Err(e) => return Err(e),
            }
            if let Some(Ok(Some(status))) = spawned.child.as_mut().map(Child::try_wait) {
                return Err(match status.code() {
                    // sudo: 1 = no/wrong password; pkexec: 126 = dismissed, 127 = not authorized
                    Some(1 | 126 | 127) if !status.success() => Error::ElevationCancelled,
                    _ => Error::Elevation(format!(
                        "the helper exited ({status}) before accepting a connection"
                    )),
                });
            }
            if Instant::now() >= deadline {
                return Err(Error::Connect {
                    addr: format!("{address}:{port}"),
                    message: format!("no connection within {}s", timeout.as_secs()),
                });
            }
            thread::sleep(opts.retry_delay);
        }
    }

    pub fn send(&mut self, kind: &str, payload: Value) -> Result<()> {
        let text = json!({ "type": kind, "payload": payload }).to_string();
        self.ws.send(WsMessage::text(text)).map_err(ws_err)
    }

    /// Stop sending heartbeats (tests use this to exercise the timeout).
    pub fn stop_heartbeats(&mut self) {
        self.heartbeats = false;
    }

    /// Next message, or `None` after `timeout`. Heartbeats keep flowing
    /// while waiting.
    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Message>> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.heartbeats && self.last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
                self.last_heartbeat = Instant::now();
                self.send("heartbeat", json!({}))?;
            }
            match self.ws.read() {
                Ok(WsMessage::Text(t)) => {
                    let v: Value = serde_json::from_str(t.as_str())
                        .map_err(|e| Error::Protocol(e.to_string()))?;
                    let kind = v
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::Protocol(t.to_string()))?;
                    return Ok(Some(Message {
                        kind: kind.to_string(),
                        payload: v.get("payload").cloned().unwrap_or(Value::Null),
                    }));
                }
                Ok(WsMessage::Close(_)) => return Err(Error::Closed),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Err(Error::Closed);
                }
                Err(tungstenite::Error::Protocol(_)) => return Err(Error::Closed), // reset without close frame
                Err(e) => return Err(ws_err(e)),
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    /// Wait for a message of `kind`, discarding others (logs, drives...).
    pub fn wait_for(&mut self, kind: &str, timeout: Duration) -> Result<Message> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(m) = self.recv(deadline - Instant::now())?
                && m.kind == kind
            {
                return Ok(m);
            }
        }
        Err(Error::Protocol(format!("timed out waiting for `{kind}`")))
    }

    /// `sourceMetadata` round trip (`selected` is a path or URL).
    pub fn source_metadata(&mut self, selected: &str, source_type: &str) -> Result<Value> {
        let params = json!({ "selected": selected, "SourceType": source_type });
        self.send("sourceMetadata", Value::String(params.to_string()))?;
        Ok(self
            .wait_for("sourceMetadata", Duration::from_secs(120))?
            .payload_json())
    }
}

fn ws_err(e: tungstenite::Error) -> Error {
    match e {
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => Error::Closed,
        e => Error::WebSocket(e.to_string()),
    }
}

/// Build the `write` payload Etcher's GUI sends (`image-writer.ts`).
pub fn write_options(image_path: &str, source_type: &str, destinations: &[Value]) -> Value {
    json!({
        "image": { "path": image_path, "SourceType": source_type, "displayName": image_path },
        "destinations": destinations,
        "SourceType": source_type,
        "autoBlockmapping": false,
        "decompressFirst": false,
    })
}

/// A random token for `SpawnOptions::token` / `ConnectOptions::token`, so
/// no other local process can grab the helper's single client slot first.
pub fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Default location of the helper next to the running executable.
pub fn helper_next_to_current_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "etcher-helper.exe"
    } else {
        "etcher-helper"
    };
    Some(exe.parent()?.join(name))
}
