//! `write`: flash an image to the requested destinations.
//! Mirrors `lib/util/child-writer.ts`, plus checks Etcher leaves to the GUI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use etcher_core::constraints::{self, ImageRequirements, Status};
use etcher_core::device::{self, TargetKind};
use etcher_core::source::Source;
use etcher_core::writer::{self, Control, FlashOptions, TargetPhase};
use etcher_drives::Drive;
use serde_json::{Value, json};

use crate::metadata;
use crate::protocol::{Emitter, StateTracker, core_error_json, error_json};

pub const SUCCESS: i32 = 0;
pub const GENERAL_ERROR: i32 = 1;

const STATE_INTERVAL: Duration = Duration::from_millis(250);

/// Shared between the session loop and the job thread.
pub struct JobCtx {
    pub emitter: Emitter,
    pub control: Arc<Control>,
    /// Set when the client sent `skip` / `cancel`: Etcher sends no `done` then.
    pub suppress_done: Arc<AtomicBool>,
}

/// A destination we've decided to write.
struct Dest {
    /// The client's drive object, echoed back in `fail` / `done`.
    json: Value,
    device: String,
    description: String,
    write_path: PathBuf,
    drive: Option<Drive>,
}

fn is_root() -> bool {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions.
    return unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    false
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// Run a `write` request to completion and return the process exit code.
pub fn run(options: &Value, ctx: &JobCtx) -> i32 {
    let em = &ctx.emitter;
    let image = options.get("image").cloned().unwrap_or(Value::Null);
    let destinations: Vec<Value> = options
        .get("destinations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let source_type = options
        .get("SourceType")
        .and_then(Value::as_str)
        .unwrap_or("File");
    let image_path = str_field(&image, "path");

    em.log(format!("Image: {image_path}"));
    em.log(format!(
        "Devices: {}",
        destinations
            .iter()
            .map(|d| str_field(d, "device"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    em.log(format!(
        "Auto blockmapping: {}",
        options.get("autoBlockmapping").unwrap_or(&Value::Null)
    ));
    em.log(format!(
        "Decompress first: {}",
        options.get("decompressFirst").unwrap_or(&Value::Null)
    ));
    if options.get("autoBlockmapping") == Some(&Value::Bool(true)) {
        em.log("note: auto blockmapping isn't supported yet; writing every block");
    }
    if options.get("decompressFirst") == Some(&Value::Bool(true)) {
        em.log("note: decompress-first isn't supported yet; streaming instead");
    }

    let drives = match etcher_drives::list() {
        Ok(d) => d,
        Err(e) => return finish_with_error(em, &format!("listing drives: {e}"), None),
    };

    // ---- source ---------------------------------------------------------
    let source_drive = image.get("drive").filter(|d| d.is_object());
    let source: Source = {
        let opened = match source_drive {
            Some(d) => match etcher_drives::find(&drives, str_field(d, "device")) {
                Some(drive) => etcher_core::source::open_file(Path::new(&drive.raw)),
                None => {
                    return finish_with_error(
                        em,
                        "the source drive isn't connected any more",
                        Some("ENODEV"),
                    );
                }
            },
            None => metadata::open(&metadata::parse_location(
                image_path,
                source_type,
                image.get("auth"),
            )),
        };
        match opened {
            Ok(s) => s,
            Err(e) => {
                return finish(
                    em,
                    ctx,
                    json!({ "errors": [core_error_json(&e)] }),
                    GENERAL_ERROR,
                );
            }
        }
    };
    let reqs = ImageRequirements::from(&source.info);
    let source_device = source_drive.map(|d| str_field(d, "device").to_string());

    // ---- destinations -----------------------------------------------------
    let mut dests = Vec::new();
    let mut early_errors = Vec::new();
    for d in &destinations {
        let device = str_field(d, "device").to_string();
        match resolve_dest(d, &device, &drives, &reqs, source_device.as_deref()) {
            Ok(dest) => dests.push(dest),
            Err(msg) => {
                let err = error_json(&msg, Some("EINVALIDDEST"));
                em.emit("fail", json!({ "device": d, "error": err }));
                early_errors.push(with_device(err, &device, str_field(d, "description")));
            }
        }
    }
    // Unmount before opening the raw device (etcher-sdk does this on open).
    dests.retain(|dest| {
        let Some(drive) = &dest.drive else {
            return true;
        };
        match etcher_drives::unmount(drive) {
            Ok(()) => true,
            Err(e) => {
                let err = error_json(
                    &format!("unmounting {}: {e}", dest.device),
                    Some("EUNMOUNT"),
                );
                em.emit("fail", json!({ "device": dest.json, "error": err }));
                early_errors.push(with_device(err, &dest.device, &dest.description));
                false
            }
        }
    });
    if dests.is_empty() {
        let results = json!({
            "devices": { "failed": early_errors.len(), "successful": 0 },
            "errors": early_errors,
        });
        return finish(em, ctx, results, GENERAL_ERROR);
    }

    // ---- flash ------------------------------------------------------------
    let paths: Vec<PathBuf> = dests.iter().map(|d| d.write_path.clone()).collect();
    let mut tracker = StateTracker::default();
    let mut last_emit: Option<(Instant, &'static str)> = None;
    let mut reported_failed = vec![false; dests.len()];
    let mut final_sent = false;
    let opts = FlashOptions {
        verify: true,
        ..Default::default()
    };
    let compressed_size = source.info.compressed_size;
    let name = source.info.inner_name.clone().or_else(|| {
        let loc = source.info.location.to_string();
        let base = loc.split(['?', '#']).next().unwrap_or(&loc).to_string();
        Path::new(&base)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    });

    let result = writer::flash_multi(source, &paths, &opts, &ctx.control, |p| {
        for (i, t) in p.targets.iter().enumerate() {
            if t.phase == TargetPhase::Failed && !reported_failed[i] {
                reported_failed[i] = true;
                let msg = t.error.clone().unwrap_or_else(|| "write failed".into());
                em.emit(
                    "fail",
                    json!({ "device": dests[i].json, "error": error_json(&msg, None) }),
                );
            }
        }
        let phase = tracker.phase(p);
        let finished = StateTracker::all_finished(p);
        let due = match last_emit {
            None => true,
            _ if finished => !final_sent, // always send the 100% state, once
            Some((t, ph)) => ph != phase || t.elapsed() >= STATE_INTERVAL,
        };
        final_sent |= finished;
        if due {
            em.emit("state", tracker.state(p));
            last_emit = Some((Instant::now(), phase));
        }
    });

    let result = match result {
        Ok(r) => r,
        Err(etcher_core::Error::Cancelled) => return GENERAL_ERROR, // `abort` already sent
        Err(e) => {
            return finish(
                em,
                ctx,
                json!({ "errors": [core_error_json(&e)] }),
                GENERAL_ERROR,
            );
        }
    };

    let mut errors = early_errors;
    for (dest, r) in dests.iter().zip(&result.targets) {
        match &r.outcome {
            Ok(_) => {
                if let Some(drive) = &dest.drive {
                    release(drive, em);
                }
            }
            Err(e) => errors.push(with_device(
                core_error_json(e),
                &dest.device,
                &dest.description,
            )),
        }
    }
    let failed = errors.len();
    let results = json!({
        "bytesWritten": result.bytes_read,
        "devices": { "failed": failed, "successful": result.succeeded() },
        "errors": errors,
        "sourceMetadata": { "size": result.bytes_read, "compressedSize": compressed_size, "name": name },
        "sourceChecksum": format!("{:016x}", result.checksum),
        "sourceChecksumType": "xxh3",
    });
    finish(
        em,
        ctx,
        results,
        if failed == 0 { SUCCESS } else { GENERAL_ERROR },
    )
}

/// Map a client-supplied destination to something we're willing to write.
/// The helper runs as root and the protocol isn't authenticated, so never
/// trust the client's `raw` path: look the drive up ourselves.
fn resolve_dest(
    json: &Value,
    device: &str,
    drives: &[Drive],
    reqs: &ImageRequirements,
    source_device: Option<&str>,
) -> Result<Dest, String> {
    let description = str_field(json, "description").to_string();
    if let Some(drive) = etcher_drives::find(drives, device) {
        if source_device.is_some_and(|s| {
            etcher_drives::find(drives, s).is_some_and(|sd| sd.device == drive.device)
        }) {
            return Err(format!("{device} is the source drive"));
        }
        for s in constraints::statuses(drive, Some(reqs)) {
            if matches!(s, Status::Locked | Status::ContainsImage) {
                return Err(format!("{device}: {}", s.message()));
            }
        }
        return Ok(Dest {
            json: json.clone(),
            device: drive.device.clone(),
            description: drive.description.clone(),
            write_path: PathBuf::from(&drive.raw),
            drive: Some(drive.clone()),
        });
    }
    // Regular files are only allowed for an unprivileged helper (tests, or
    // writing an image file), where they can't touch anything the user couldn't.
    let path = PathBuf::from(device);
    if !is_root()
        && !device.starts_with("/dev/")
        && device::target_kind(&path).ok() == Some(TargetKind::File)
    {
        return Ok(Dest {
            json: json.clone(),
            device: device.to_string(),
            description,
            write_path: path,
            drive: None,
        });
    }
    Err(format!(
        "{device} is not a whole drive that is currently connected"
    ))
}

/// After a successful flash: unmount the freshly written partitions macOS
/// auto-mounts (etcher-sdk's `unmountOnSuccess`); on Linux, re-read the
/// partition table.
fn release(drive: &Drive, em: &Emitter) {
    #[cfg(target_os = "macos")]
    let r = etcher_drives::unmount(drive);
    #[cfg(not(target_os = "macos"))]
    let r = etcher_drives::eject(drive);
    if let Err(e) = r {
        em.log(format!("warning: couldn't release {}: {e}", drive.device));
    }
}

fn with_device(mut err: Value, device: &str, description: &str) -> Value {
    err["device"] = Value::String(device.to_string());
    err["description"] = Value::String(description.to_string());
    err
}

fn finish_with_error(em: &Emitter, msg: &str, code: Option<&str>) -> i32 {
    em.emit(
        "done",
        json!({ "results": { "errors": [error_json(msg, code)] } }),
    );
    GENERAL_ERROR
}

fn finish(em: &Emitter, ctx: &JobCtx, results: Value, code: i32) -> i32 {
    if !ctx.suppress_done.load(Ordering::Relaxed) {
        em.emit("done", json!({ "results": results }));
    }
    code
}
