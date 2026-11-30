//! `etcher-helper`: the privileged flashing process.
//!
//! A drop-in replacement for Etcher's Node sidecar (`lib/util/api.ts`). It
//! speaks the same WebSocket protocol, honours the same environment variables
//! (`ETCHER_SERVER_ADDRESS`, `ETCHER_SERVER_PORT`, `ETCHER_TERMINATE_TIMEOUT`,
//! also accepted as `--KEY=value` arguments), and exits after one job, like
//! the original.
//!
//! The original listens on an unauthenticated WebSocket while running as
//! root. This one also:
//! * only binds loopback addresses;
//! * rejects handshakes from web pages (a browser `Origin` that isn't local),
//!   so a malicious site can't drive it;
//! * serves exactly one client;
//! * with `ETCHER_RS_TOKEN` set, requires the request path `/<token>`;
//! * re-checks every destination against its own drive list.

mod flash;
mod metadata;
mod protocol;
mod scan;

use std::io;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use etcher_core::writer::Control;
use serde_json::{Value, json};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::{Message, WebSocket};

use crate::flash::{GENERAL_ERROR, JobCtx, SUCCESS};
use crate::protocol::{Emitter, Outgoing};

const POLL: Duration = Duration::from_millis(25);

struct Config {
    host: IpAddr,
    port: u16,
    terminate_timeout: Option<Duration>,
    token: Option<String>,
}

/// Etcher's `injectEnvFromArgs`: `--KEY=value` sets KEY unless already set.
fn env_from_args() -> Vec<(String, String)> {
    std::env::args()
        .skip(1)
        .filter_map(|a| {
            let rest = a.strip_prefix("--")?;
            let (k, v) = rest.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

fn config() -> Result<Config, String> {
    let args = env_from_args();
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .or_else(|| args.iter().find(|(ak, _)| ak == k).map(|(_, v)| v.clone()))
    };
    let host: IpAddr = get("ETCHER_SERVER_ADDRESS")
        .unwrap_or_else(|| "127.0.0.1".into())
        .parse()
        .map_err(|e| format!("invalid ETCHER_SERVER_ADDRESS: {e}"))?;
    if !host.is_loopback() {
        return Err(format!("refusing to listen on non-loopback address {host}"));
    }
    let port = get("ETCHER_SERVER_PORT")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "3434".into())
        .parse()
        .map_err(|e| format!("invalid ETCHER_SERVER_PORT: {e}"))?;
    let timeout_ms: i64 = get("ETCHER_TERMINATE_TIMEOUT")
        .unwrap_or_else(|| "10000".into())
        .parse()
        .map_err(|e| format!("invalid ETCHER_TERMINATE_TIMEOUT: {e}"))?;
    Ok(Config {
        host,
        port,
        terminate_timeout: (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms as u64)),
        token: get("ETCHER_RS_TOKEN").filter(|t| !t.is_empty()),
    })
}

/// Browsers always send `Origin`; native clients usually don't. Allow local
/// app origins (Electron `file://`, Tauri, localhost dev servers) only.
fn origin_allowed(origin: &str) -> bool {
    let o = origin.to_ascii_lowercase();
    if o == "null"
        || o.starts_with("file://")
        || o.starts_with("tauri://")
        || o == "https://tauri.localhost"
        || o == "http://tauri.localhost"
    {
        return true;
    }
    let Some(rest) = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"))
    else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    let host = host
        .rsplit_once(':')
        .map(|(h, port)| {
            if port.chars().all(|c| c.is_ascii_digit()) {
                h
            } else {
                host
            }
        })
        .unwrap_or(host);
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn reject(status: u16, why: &str) -> ErrorResponse {
    let mut r = ErrorResponse::new(Some(why.to_string()));
    *r.status_mut() = tungstenite::http::StatusCode::from_u16(status).expect("valid status");
    r
}

#[allow(clippy::result_large_err)] // the callback signature is fixed by tungstenite
fn handshake(stream: TcpStream, token: Option<&str>) -> Result<WebSocket<TcpStream>, String> {
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let callback = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok())
            && !origin_allowed(origin)
        {
            return Err(reject(403, "origin not allowed"));
        }
        if let Some(token) = token
            && req.uri().path().trim_start_matches('/') != token
        {
            return Err(reject(403, "bad token"));
        }
        Ok(resp)
    };
    tungstenite::accept_hdr(stream, callback).map_err(|e| e.to_string())
}

fn is_timeout(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if matches!(io.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

struct Session {
    ws: WebSocket<TcpStream>,
    out_rx: Receiver<Outgoing>,
    emitter: Emitter,
    control: Arc<Control>,
    suppress_done: Arc<AtomicBool>,
    job: Option<JoinHandle<i32>>,
    scanning: bool,
    deadline: Option<Instant>,
    terminate_timeout: Option<Duration>,
    /// Exit once the running job finishes (after cancel/skip).
    exit_after_job: Option<i32>,
}

impl Session {
    fn flush_outgoing(&mut self) {
        while let Ok(msg) = self.out_rx.try_recv() {
            let text = json!({ "type": msg.kind, "payload": msg.payload }).to_string();
            if self.ws.send(Message::text(text)).is_err() {
                break;
            }
        }
    }

    /// Stop any running job, send what's queued, close, exit.
    fn shutdown(mut self, code: i32) -> ExitCode {
        if let Some(job) = self.job.take() {
            self.control.cancel();
            let _ = job.join();
        }
        self.flush_outgoing();
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
        ExitCode::from(code as u8)
    }

    fn handle(&mut self, text: &str) -> Option<i32> {
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            self.emitter.log("ignoring malformed message");
            return None;
        };
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
        match kind {
            "ready" => {
                self.emitter.log("Ready ...");
                self.deadline = None; // like Etcher: the initial timer stops here
            }
            "heartbeat" => self.deadline = self.terminate_timeout.map(|t| Instant::now() + t),
            "terminate" => return Some(SUCCESS),
            "scan" => {
                self.emitter.log("Scan requested");
                if !self.scanning {
                    self.scanning = true;
                    scan::start(self.emitter.clone());
                }
            }
            "sourceMetadata" => {
                self.emitter.log("sourceMetadata requested");
                let em = self.emitter.clone();
                thread::spawn(move || {
                    let v = metadata::handle(&payload, &em);
                    em.emit("sourceMetadata", Value::String(v.to_string()));
                });
            }
            "write" => {
                self.emitter.log("write requested");
                if self.job.is_some() {
                    self.emitter.log("a write is already running; ignoring");
                    return None;
                }
                let ctx = JobCtx {
                    emitter: self.emitter.clone(),
                    control: self.control.clone(),
                    suppress_done: self.suppress_done.clone(),
                };
                self.job = Some(thread::spawn(move || flash::run(&payload, &ctx)));
            }
            "cancel" | "skip" => {
                let skip = kind == "skip";
                self.emitter
                    .log(if skip { "Skip validation" } else { "Abort" });
                self.suppress_done.store(true, Ordering::Relaxed);
                if skip {
                    self.control.skip_verify(); // finishes cleanly; no half-written chunk
                } else {
                    self.control.cancel();
                }
                self.emitter
                    .emit(if skip { "skip" } else { "abort" }, Value::Null);
                if self.job.is_none() {
                    return Some(GENERAL_ERROR);
                }
                self.exit_after_job = Some(GENERAL_ERROR);
            }
            other => self.emitter.log(format!("Unknown message type: {other}")),
        }
        None
    }
}

fn main() -> ExitCode {
    let cfg = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("etcher-helper: {e}");
            return ExitCode::from(GENERAL_ERROR as u8);
        }
    };

    let signalled = Arc::new(AtomicBool::new(false));
    {
        let s = signalled.clone();
        let _ = ctrlc::set_handler(move || s.store(true, Ordering::Relaxed));
    }

    let listener = match TcpListener::bind((cfg.host, cfg.port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "etcher-helper: can't listen on {}:{}: {e}",
                cfg.host, cfg.port
            );
            return ExitCode::from(GENERAL_ERROR as u8);
        }
    };
    listener.set_nonblocking(true).expect("set_nonblocking");
    println!(
        "etcher-helper {} waiting for connection on ws://{}:{}",
        env!("CARGO_PKG_VERSION"),
        cfg.host,
        cfg.port
    );

    // Wait for one client (terminate if none arrives in time).
    let start_deadline = cfg.terminate_timeout.map(|t| Instant::now() + t);
    let ws = loop {
        if signalled.load(Ordering::Relaxed) {
            return ExitCode::SUCCESS;
        }
        if start_deadline.is_some_and(|d| Instant::now() > d) {
            println!("no connection within the terminate timeout, exiting");
            return ExitCode::SUCCESS;
        }
        match listener.accept() {
            Ok((stream, peer)) => match handshake(stream, cfg.token.as_deref()) {
                Ok(ws) => {
                    println!("connection established from {peer}");
                    break ws;
                }
                Err(e) => println!("rejected connection from {peer}: {e}"),
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(e) => {
                eprintln!("accept failed: {e}");
                thread::sleep(POLL);
            }
        }
    };
    drop(listener); // one client only
    ws.get_ref()
        .set_read_timeout(Some(POLL))
        .expect("set_read_timeout");

    let (out_tx, out_rx) = channel();
    let emitter = Emitter::new(out_tx);
    let mut session = Session {
        ws,
        out_rx,
        emitter: emitter.clone(),
        control: Arc::new(Control::default()),
        suppress_done: Arc::new(AtomicBool::new(false)),
        job: None,
        scanning: false,
        deadline: start_deadline,
        terminate_timeout: cfg.terminate_timeout,
        exit_after_job: None,
    };
    // Etcher's helper announces itself as soon as the socket is open.
    emitter.emit("ready", json!({}));

    loop {
        session.flush_outgoing();
        if signalled.load(Ordering::Relaxed) {
            return session.shutdown(SUCCESS);
        }
        if session.deadline.is_some_and(|d| Instant::now() > d) {
            println!("no heartbeat within the terminate timeout, exiting");
            return session.shutdown(SUCCESS);
        }
        if session.job.as_ref().is_some_and(JoinHandle::is_finished) {
            let code = session
                .job
                .take()
                .expect("job")
                .join()
                .unwrap_or(GENERAL_ERROR);
            let code = session.exit_after_job.unwrap_or(code);
            return session.shutdown(code); // one job per process, like Etcher
        }
        match session.ws.read() {
            Ok(Message::Text(text)) => {
                if let Some(code) = session.handle(text.as_str()) {
                    return session.shutdown(code);
                }
            }
            Ok(Message::Close(_)) => return session.shutdown(SUCCESS),
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(_) => return session.shutdown(SUCCESS), // client went away
        }
    }
}

#[cfg(test)]
mod tests {
    use super::origin_allowed;

    #[test]
    fn origins() {
        for ok in [
            "file://",
            "null",
            "tauri://localhost",
            "http://localhost:3000",
            "http://127.0.0.1:1212",
            "https://tauri.localhost",
        ] {
            assert!(origin_allowed(ok), "{ok}");
        }
        for bad in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.nip.io",
            "chrome-extension://abc",
        ] {
            assert!(!origin_allowed(bad), "{bad}");
        }
    }
}
