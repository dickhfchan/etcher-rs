//! Cross-platform drive enumeration and unmount/eject (Rust stand-in for
//! the `drivelist` native module Etcher uses).

use serde::Serialize;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Mountpoint {
    pub path: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Drive {
    /// Device node, e.g. `/dev/disk4` or `/dev/sdb`.
    pub device: String,
    /// Node to use for raw I/O, e.g. `/dev/rdisk4` (same as `device` on Linux).
    pub raw: String,
    pub description: String,
    pub size: Option<u64>,
    pub mountpoints: Vec<Mountpoint>,
    pub bus_type: Option<String>,
    pub is_system: bool,
    pub is_removable: bool,
    pub is_read_only: bool,
    pub is_virtual: bool,
    pub is_usb: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to run {command}: {source}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{command} failed: {stderr}")]
    CommandFailed { command: String, stderr: String },
    #[error("failed to parse {what}: {message}")]
    Parse { what: String, message: String },
    #[error("unmounting {path} failed: {source}")]
    Unmount {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("drive listing is not supported on this platform yet")]
    Unsupported,
}

pub type Result<T> = std::result::Result<T, Error>;

/// List whole-disk drives (not partitions).
pub fn list() -> Result<Vec<Drive>> {
    #[cfg(target_os = "macos")]
    return macos::list();
    #[cfg(target_os = "linux")]
    return linux::list();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(Error::Unsupported)
}

/// Unmount every filesystem on the drive so it can be written to.
pub fn unmount(drive: &Drive) -> Result<()> {
    #[cfg(target_os = "macos")]
    return macos::unmount(drive);
    #[cfg(target_os = "linux")]
    return linux::unmount(drive);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = drive;
        Err(Error::Unsupported)
    }
}

/// Eject the drive after flashing (macOS) / ask the kernel to re-read its
/// partition table (Linux).
pub fn eject(drive: &Drive) -> Result<()> {
    #[cfg(target_os = "macos")]
    return macos::eject(drive);
    #[cfg(target_os = "linux")]
    return linux::eject(drive);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = drive;
        Err(Error::Unsupported)
    }
}

/// Find a drive by any of the names a user might type
/// (`disk4`, `/dev/disk4`, `/dev/rdisk4`, `sdb`, `/dev/sdb`).
pub fn find<'a>(drives: &'a [Drive], name: &str) -> Option<&'a Drive> {
    let norm = |s: &str| -> String {
        let s = s.strip_prefix("/dev/").unwrap_or(s);
        s.strip_prefix('r')
            .filter(|r| r.starts_with("disk"))
            .unwrap_or(s)
            .to_string()
    };
    let want = norm(name);
    drives
        .iter()
        .find(|d| norm(&d.device) == want || norm(&d.raw) == want)
}

#[allow(dead_code)]
pub(crate) fn run(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let command = format!("{cmd} {}", args.join(" "));
    let out = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|source| Error::Spawn {
            command: command.clone(),
            source,
        })?;
    if !out.status.success() {
        return Err(Error::CommandFailed {
            command,
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(device: &str, raw: &str) -> Drive {
        Drive {
            device: device.into(),
            raw: raw.into(),
            description: String::new(),
            size: None,
            mountpoints: vec![],
            bus_type: None,
            is_system: false,
            is_removable: true,
            is_read_only: false,
            is_virtual: false,
            is_usb: true,
        }
    }

    #[test]
    fn find_accepts_aliases() {
        let drives = [
            drive("/dev/disk4", "/dev/rdisk4"),
            drive("/dev/sdb", "/dev/sdb"),
        ];
        for name in ["disk4", "/dev/disk4", "/dev/rdisk4", "rdisk4"] {
            assert_eq!(find(&drives, name).unwrap().device, "/dev/disk4", "{name}");
        }
        assert_eq!(find(&drives, "sdb").unwrap().device, "/dev/sdb");
        assert!(find(&drives, "disk4s1").is_none());
        assert!(find(&drives, "disk40").is_none());
    }
}
