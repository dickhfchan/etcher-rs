//! JSON shapes of Etcher's sidecar protocol (`lib/util/api.ts`,
//! `lib/gui/app/modules/api.ts`): every message is `{"type": ..., "payload": ...}`.

use std::sync::mpsc::Sender;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use etcher_core::Error as CoreError;
use etcher_core::writer::{MultiProgress, TargetPhase};
use etcher_drives::Drive;
use serde_json::{Value, json};

/// An outgoing message for the client.
pub struct Outgoing {
    pub kind: String,
    pub payload: Value,
}

/// Cloneable handle worker threads use to talk to the client.
#[derive(Clone)]
pub struct Emitter {
    tx: Sender<Outgoing>,
}

impl Emitter {
    pub fn new(tx: Sender<Outgoing>) -> Self {
        Self { tx }
    }

    pub fn emit(&self, kind: &str, payload: Value) {
        let _ = self.tx.send(Outgoing {
            kind: kind.to_string(),
            payload,
        });
    }

    /// Like Etcher's `log()`: print locally and forward to the client.
    pub fn log(&self, message: impl Into<String>) {
        let message = message.into();
        println!("{message}");
        self.emit("log", Value::String(message));
    }
}

/// A drive in `drivelist`'s JSON shape (plus `displayName`, which
/// etcher-sdk adds and the GUI displays).
pub fn drive_json(d: &Drive) -> Value {
    json!({
        "blockSize": 512,
        "busType": d.bus_type.clone().unwrap_or_else(|| "UNKNOWN".into()),
        "busVersion": null,
        "description": d.description,
        "device": d.device,
        // The GUI only records per-device failures for drives with a devicePath.
        "devicePath": d.device,
        "displayName": d.device,
        "enumerator": "",
        "error": null,
        "isCard": null,
        "isReadOnly": d.is_read_only,
        "isRemovable": d.is_removable,
        "isSCSI": null,
        "isSystem": d.is_system,
        "isUAS": null,
        "isUSB": d.is_usb,
        "isVirtual": d.is_virtual,
        "logicalBlockSize": 512,
        "mountpoints": d.mountpoints.iter().map(|m| json!({"path": m.path, "label": m.label})).collect::<Vec<_>>(),
        "partitionTableType": null,
        "raw": d.raw,
        "size": d.size,
    })
}

/// Etcher's `errors.toJSON` shape.
pub fn error_json(message: &str, code: Option<&str>) -> Value {
    json!({ "name": "Error", "message": message, "code": code })
}

pub fn core_error_json(e: &CoreError) -> Value {
    error_json(&e.chain(), error_code(e))
}

/// Node-style error codes, which the GUI uses to pick user-facing messages.
pub fn error_code(e: &CoreError) -> Option<&'static str> {
    match e {
        CoreError::Io { source, .. } => source.raw_os_error().and_then(errno_name),
        CoreError::TargetTooSmall { .. } => Some("ENOSPC"),
        CoreError::VerifyMismatch | CoreError::VerifyShortRead { .. } => Some("EVALIDATION"),
        CoreError::Cancelled => Some("ECANCELED"),
        CoreError::Http(_) => Some("EHTTP"),
        CoreError::InvalidSource(_) | CoreError::SourceInterrupted => Some("EINVALIDSOURCE"),
    }
}

fn errno_name(errno: i32) -> Option<&'static str> {
    Some(match errno {
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::EBUSY => "EBUSY",
        libc::EIO => "EIO",
        libc::ENXIO => "ENXIO",
        libc::ENODEV => "ENODEV",
        libc::ENOSPC => "ENOSPC",
        libc::EINVAL => "EINVAL",
        libc::EROFS => "EROFS",
        libc::EPIPE => "EPIPE",
        libc::ETIMEDOUT => "ETIMEDOUT",
        _ => return None,
    })
}

pub fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Turns `MultiProgress` snapshots into etcher-sdk's
/// `MultiDestinationProgress` (type, percentage, speed, eta, ...).
pub struct StateTracker {
    start_ms: u64,
    phase: &'static str,
    phase_start: Instant,
    sample: Option<(Instant, u64)>,
    speed: f64,
    raw_sample: Option<(Instant, u64)>,
    raw_speed: f64,
    /// Last position reported while targets were still running.
    last_position: u64,
}

impl Default for StateTracker {
    fn default() -> Self {
        Self {
            start_ms: epoch_ms(),
            phase: "flashing",
            phase_start: Instant::now(),
            sample: None,
            speed: 0.0,
            raw_sample: None,
            raw_speed: 0.0,
            last_position: 0,
        }
    }
}

/// Update a smoothed bytes/second estimate from (time, position) samples.
fn update_speed(sample: &mut Option<(Instant, u64)>, speed: &mut f64, now: Instant, pos: u64) {
    match *sample {
        Some((t, p)) => {
            let dt = now.duration_since(t).as_secs_f64();
            if dt >= 0.5 {
                let inst = pos.saturating_sub(p) as f64 / dt;
                *speed = if *speed == 0.0 {
                    inst
                } else {
                    0.7 * *speed + 0.3 * inst
                };
                *sample = Some((now, pos));
            }
        }
        None => *sample = Some((now, pos)),
    }
}

impl StateTracker {
    /// Phase name for this snapshot (changes are always emitted).
    pub fn phase_of(p: &MultiProgress) -> &'static str {
        let any = |ph: TargetPhase| p.targets.iter().any(|t| t.phase == ph);
        if any(TargetPhase::Pending) || any(TargetPhase::Flashing) {
            "flashing"
        } else if any(TargetPhase::Verifying) {
            "verifying"
        } else {
            "flashing"
        }
    }

    /// Phase to report: once every target has finished, stay on the last
    /// phase instead of snapping back to "flashing".
    pub fn phase(&self, p: &MultiProgress) -> &'static str {
        if Self::all_finished(p) {
            self.phase
        } else {
            Self::phase_of(p)
        }
    }

    pub fn all_finished(p: &MultiProgress) -> bool {
        p.targets
            .iter()
            .all(|t| matches!(t.phase, TargetPhase::Done | TargetPhase::Failed))
    }

    pub fn state(&mut self, p: &MultiProgress) -> Value {
        let now = Instant::now();
        let phase = self.phase(p);
        if phase != self.phase {
            self.phase = phase;
            self.phase_start = now;
            self.sample = None;
            self.speed = 0.0;
        }
        let in_phase = |t: &&etcher_core::writer::TargetState| match phase {
            "verifying" => t.phase == TargetPhase::Verifying,
            _ => matches!(t.phase, TargetPhase::Flashing | TargetPhase::Pending),
        };
        // Report the slowest destination, like a progress bar for the batch.
        let position = if Self::all_finished(p) {
            // 100% only if something actually completed; if every target
            // failed, freeze where they stopped instead of claiming 100%.
            if p.targets.iter().any(|t| t.phase == TargetPhase::Done) {
                p.total.unwrap_or(p.read)
            } else {
                self.last_position
            }
        } else {
            p.targets
                .iter()
                .filter(in_phase)
                .map(|t| t.bytes)
                .min()
                .unwrap_or(0)
        };
        self.last_position = position;
        let active = p
            .targets
            .iter()
            .filter(|t| !matches!(t.phase, TargetPhase::Failed | TargetPhase::Done))
            .count();
        let failed = p
            .targets
            .iter()
            .filter(|t| t.phase == TargetPhase::Failed)
            .count();

        update_speed(&mut self.sample, &mut self.speed, now, position);
        update_speed(&mut self.raw_sample, &mut self.raw_speed, now, p.raw_read);

        let percentage = match (p.total, p.total_estimated, p.compressed_size) {
            (Some(total), false, _) if total > 0 => Some(position as f64 / total as f64 * 100.0),
            // Size unknown while decompressing: use how much of the file/download we've consumed.
            (_, true, Some(c)) if c > 0 && phase == "flashing" => {
                Some(p.raw_read as f64 / c as f64 * 100.0)
            }
            _ => None,
        }
        .map(|x| x.clamp(0.0, 100.0));

        let elapsed = now.duration_since(self.phase_start).as_secs_f64();
        let eta = percentage
            .filter(|pct| *pct > 0.5 && elapsed > 1.0)
            .map(|pct| (elapsed * (100.0 - pct) / pct).round());

        json!({
            "active": active,
            "failed": failed,
            "type": phase,
            "size": p.total,
            "compressedSize": p.compressed_size,
            "isSizeEstimated": p.total_estimated,
            "startTime": self.start_ms,
            "position": position,
            "bytesWritten": position,
            "speed": self.speed,
            "averageSpeed": if elapsed > 0.0 { position as f64 / elapsed } else { 0.0 },
            "percentage": percentage,
            "eta": eta,
            "rootStreamPosition": p.raw_read,
            "rootStreamSpeed": self.raw_speed,
            "sparse": false,
        })
    }
}

/// `decodeURIComponent` for the JSON-in-URL form Etcher uses for HTTP sources.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(
            percent_decode("%7B%22url%22%3A%22x%22%7D"),
            r#"{"url":"x"}"#
        );
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%é"), "%é"); // no panic on multi-byte chars
    }
}
