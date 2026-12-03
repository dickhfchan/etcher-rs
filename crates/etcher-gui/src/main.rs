//! etcher-rs desktop app (Tauri v2).
//!
//! Like Etcher, the GUI never runs as root. Unlike Etcher it doesn't need a
//! helper to list drives or inspect images: those are unprivileged and done
//! in-process. Only the write goes through `etcher-helper`, started with an
//! administrator prompt and driven over the Etcher-compatible protocol.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread;
use std::time::Duration;

use etcher_client::{Client, ConnectOptions, SpawnOptions, write_options};
use etcher_core::constraints::{self, ImageRequirements, Severity, Status};
use etcher_core::partitions;
use etcher_core::source::{self, Location, SourceInfo};
use etcher_drives::Drive;
use serde::Serialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager, State};

/// The image the user picked.
#[derive(Clone)]
struct Selected {
    location: Location,
    info: SourceInfo,
}

enum Ctl {
    Cancel,
    Skip,
}

#[derive(Default)]
struct AppState {
    image: Mutex<Option<Selected>>,
    flash: Mutex<Option<Sender<Ctl>>>,
}

#[derive(Serialize)]
struct ImageView {
    location: String,
    name: String,
    is_url: bool,
    compression: &'static str,
    size: Option<u64>,
    size_estimated: bool,
    compressed_size: Option<u64>,
    partition_table: Option<String>,
    partitions: usize,
}

#[derive(Serialize)]
struct StatusView {
    kind: String,
    severity: &'static str,
    message: &'static str,
}

#[derive(Serialize)]
struct DriveView {
    device: String,
    description: String,
    size: Option<u64>,
    mountpoints: Vec<String>,
    is_system: bool,
    is_virtual: bool,
    is_usb: bool,
    is_removable: bool,
    statuses: Vec<StatusView>,
    /// No blocking (error) statuses.
    selectable: bool,
    /// Needs an extra "are you sure?" (system or >128 GB).
    needs_confirmation: bool,
}

fn status_view(s: Status) -> StatusView {
    StatusView {
        kind: format!("{s:?}"),
        severity: if s.severity() == Severity::Error {
            "error"
        } else {
            "warning"
        },
        message: s.message(),
    }
}

fn image_name(location: &Location, info: &SourceInfo) -> String {
    if let Some(inner) = &info.inner_name {
        return inner.rsplit('/').next().unwrap_or(inner).to_string();
    }
    let s = location.to_string();
    let base = s.split(['?', '#']).next().unwrap_or(&s);
    base.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(base)
        .to_string()
}

#[tauri::command]
fn pick_image() -> Option<String> {
    let exts: Vec<&str> = source::SUPPORTED_EXTENSIONS.to_vec();
    rfd::FileDialog::new()
        .set_title("Select an OS image")
        .add_filter("OS images", &exts)
        .add_filter("All files", &["*"])
        .pick_file()
        .map(|p| p.display().to_string())
}

#[tauri::command]
async fn inspect_image(location: String, state: State<'_, AppState>) -> Result<ImageView, String> {
    let loc = Location::parse(location.trim());
    let loc2 = loc.clone();
    let (info, head) = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        let mut src = source::open(&loc2).map_err(|e| e.chain())?;
        let info = src.info.clone();
        let head = source::read_head_of(&mut src, 1 << 20).map_err(|e| e.chain())?;
        Ok((info, head))
    })
    .await
    .map_err(|e| e.to_string())??;
    let table = partitions::parse(&head);
    let view = ImageView {
        location: loc.to_string(),
        name: image_name(&loc, &info),
        is_url: matches!(loc, Location::Url(_)),
        compression: info.compression.name(),
        size: info.size,
        size_estimated: info.size_estimated,
        compressed_size: info.compressed_size,
        partition_table: table
            .as_ref()
            .map(|t| format!("{:?}", t.kind).to_uppercase()),
        partitions: table.map_or(0, |t| t.partitions.len()),
    };
    *state.image.lock().unwrap() = Some(Selected {
        location: loc,
        info,
    });
    Ok(view)
}

#[tauri::command]
fn clear_image(state: State<'_, AppState>) {
    *state.image.lock().unwrap() = None;
}

#[tauri::command]
async fn list_drives(
    show_hidden: bool,
    state: State<'_, AppState>,
) -> Result<Vec<DriveView>, String> {
    let reqs = state
        .image
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| ImageRequirements::from(&s.info));
    let drives = tauri::async_runtime::spawn_blocking(etcher_drives::list)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(drives
        .into_iter()
        .filter(|d| show_hidden || (!d.is_system && !d.is_virtual))
        .map(|d| {
            let statuses = constraints::statuses(&d, reqs.as_ref());
            DriveView {
                selectable: !statuses.iter().any(|s| s.severity() == Severity::Error),
                needs_confirmation: statuses
                    .iter()
                    .any(|s| matches!(s, Status::System | Status::Large)),
                statuses: statuses.into_iter().map(status_view).collect(),
                mountpoints: {
                    let mut m: Vec<String> = d.mountpoints.iter().map(|m| m.path.clone()).collect();
                    m.dedup();
                    m
                },
                device: d.device,
                description: d.description,
                size: d.size,
                is_system: d.is_system,
                is_virtual: d.is_virtual,
                is_usb: d.is_usb,
                is_removable: d.is_removable,
            }
        })
        .collect())
}

fn helper_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("ETCHER_RS_HELPER") {
        return Ok(PathBuf::from(p));
    }
    let p = etcher_client::helper_next_to_current_exe().ok_or("can't locate etcher-helper")?;
    if p.exists() {
        Ok(p)
    } else {
        Err(format!("etcher-helper not found at {}", p.display()))
    }
}

#[tauri::command]
fn start_flash(
    devices: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut flash = state.flash.lock().unwrap();
    if flash.is_some() {
        return Err("a flash is already running".into());
    }
    let image = state
        .image
        .lock()
        .unwrap()
        .clone()
        .ok_or("select an image first")?;
    if devices.is_empty() {
        return Err("select at least one drive".into());
    }
    // Re-check against a fresh drive list: drives may have changed since the
    // user picked them. (The helper checks again, as root.)
    let all = etcher_drives::list().map_err(|e| e.to_string())?;
    let reqs = ImageRequirements::from(&image.info);
    let mut drives = Vec::new();
    for name in &devices {
        let d = etcher_drives::find(&all, name).ok_or(format!("{name} is no longer connected"))?;
        if let Some(s) = constraints::statuses(d, Some(&reqs))
            .into_iter()
            .find(|s| s.severity() == Severity::Error)
        {
            return Err(format!("{}: {}", d.device, s.message()));
        }
        drives.push(d.clone());
    }
    let helper = helper_path()?;

    let (tx, rx) = channel();
    *flash = Some(tx);
    drop(flash);
    thread::spawn(move || {
        if let Err(e) = run_flash(&app, &helper, &image, &drives, rx) {
            let _ = app.emit("flash-error", e);
        }
        *app.state::<AppState>().flash.lock().unwrap() = None;
        let _ = app.emit("flash-finished", ());
    });
    Ok(())
}

fn free_port() -> Result<u16, String> {
    Ok(TcpListener::bind("127.0.0.1:0")
        .map_err(|e| e.to_string())?
        .local_addr()
        .map_err(|e| e.to_string())?
        .port())
}

fn run_flash(
    app: &AppHandle,
    helper: &std::path::Path,
    image: &Selected,
    drives: &[Drive],
    rx: Receiver<Ctl>,
) -> Result<(), String> {
    let _ = app.emit("flash-stage", "authorizing");
    let port = free_port()?;
    let token = etcher_client::random_token();
    // ETCHER_RS_NO_ELEVATE=1 runs the helper as the current user (works for
    // drives you own, e.g. macOS RAM disks; used for development/testing).
    let privileged =
        std::env::var("ETCHER_RS_NO_ELEVATE").map_or(true, |v| v.is_empty() || v == "0");
    let opts = SpawnOptions {
        port,
        token: Some(token.clone()),
        privileged,
        ..Default::default()
    };
    let mut spawned = etcher_client::spawn(helper, &opts).map_err(|e| e.to_string())?;
    let connect = ConnectOptions {
        token: Some(token),
        retry_delay: Duration::from_millis(250),
        ..Default::default()
    };
    // Generous timeout: the user may take a while to type their password.
    let mut client = match Client::connect_spawned(
        "127.0.0.1",
        port,
        &connect,
        &mut spawned,
        Duration::from_secs(300),
    ) {
        Ok(c) => c,
        Err(etcher_client::Error::ElevationCancelled) => {
            let _ = app.emit("flash-ended", "auth-cancelled");
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };

    let (path, source_type) = match &image.location {
        Location::File(p) => (p.display().to_string(), "File"),
        Location::Url(u) => (u.clone(), "Http"),
    };
    let dests: Vec<Value> = drives
        .iter()
        .map(|d| json!({ "device": d.device, "raw": d.raw, "description": d.description, "size": d.size, "displayName": d.device }))
        .collect();
    let _ = app.emit("flash-stage", "flashing");
    client
        .send("write", write_options(&path, source_type, &dests))
        .map_err(|e| e.to_string())?;

    loop {
        match rx.try_recv() {
            Ok(Ctl::Cancel) => client
                .send("cancel", json!("cancel"))
                .map_err(|e| e.to_string())?,
            Ok(Ctl::Skip) => client
                .send("skip", json!("skip"))
                .map_err(|e| e.to_string())?,
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
        }
        let msg = match client.recv(Duration::from_millis(100)) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(etcher_client::Error::Closed) => {
                return Err("The writer process ended unexpectedly. Please try again.".into());
            }
            Err(e) => return Err(e.to_string()),
        };
        match msg.kind.as_str() {
            "state" => {
                let _ = app.emit("flash-state", msg.payload);
            }
            "fail" => {
                eprintln!("helper fail: {}", msg.payload);
                let _ = app.emit("flash-fail", msg.payload);
            }
            "done" => {
                eprintln!("helper done: {}", msg.payload["results"]);
                let _ = app.emit("flash-done", msg.payload["results"].clone());
                return Ok(());
            }
            "abort" => {
                let _ = app.emit("flash-ended", "cancelled");
                return Ok(());
            }
            "skip" => {
                let _ = app.emit("flash-ended", "skipped");
                return Ok(());
            }
            "log" => println!("helper: {}", msg.payload.as_str().unwrap_or("")),
            _ => {}
        }
    }
}

#[tauri::command]
fn cancel_flash(state: State<'_, AppState>) {
    if let Some(tx) = state.flash.lock().unwrap().as_ref() {
        let _ = tx.send(Ctl::Cancel);
    }
}

#[tauri::command]
fn skip_verify(state: State<'_, AppState>) {
    if let Some(tx) = state.flash.lock().unwrap().as_ref() {
        let _ = tx.send(Ctl::Skip);
    }
}

/// Cancel any running flash, wait for the helper to stop, then quit.
#[tauri::command]
fn cancel_and_quit(app: AppHandle) {
    if let Some(tx) = app.state::<AppState>().flash.lock().unwrap().as_ref() {
        let _ = tx.send(Ctl::Cancel);
    }
    thread::spawn(move || {
        for _ in 0..100 {
            if app.state::<AppState>().flash.lock().unwrap().is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        app.exit(0);
    });
}

/// `ETCHER_RS_AUTOTEST="<image>|<dev>[,<dev>]"` makes the UI select the image
/// and drives and press Flash by itself (end-to-end testing).
#[tauri::command]
fn autotest() -> Option<Value> {
    let spec = std::env::var("ETCHER_RS_AUTOTEST").ok()?;
    let (image, devices) = spec.split_once('|')?;
    Some(json!({ "image": image, "devices": devices.split(',').collect::<Vec<_>>() }))
}

fn main() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            pick_image,
            inspect_image,
            clear_image,
            list_drives,
            start_flash,
            cancel_flash,
            skip_verify,
            cancel_and_quit,
            autotest
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let flashing = window.state::<AppState>().flash.lock().unwrap().is_some();
                if flashing {
                    // Closing mid-flash would leave the drive half-written; ask first.
                    api.prevent_close();
                    let _ = window.emit("close-requested-while-flashing", ());
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running etcher-rs");
}
