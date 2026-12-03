//! Linux drive listing via `lsblk --json`.

use std::ffi::CString;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::{Drive, Error, Mountpoint, Result, run};

const COLUMNS: &str = "NAME,KNAME,TYPE,SIZE,MODEL,VENDOR,TRAN,RM,RO,HOTPLUG,MOUNTPOINT,LABEL";
const SYSTEM_MOUNTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/efi",
    "/usr",
    "/var",
    "/home",
    "[SWAP]",
];

/// lsblk emits booleans as true/false, "1"/"0" or 1/0 depending on version.
fn flag(v: &Value, k: &str) -> bool {
    match v.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "1" || s == "true",
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        _ => false,
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn size_of(v: &Value) -> Option<u64> {
    match v.get("size")? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn collect_mounts(v: &Value, out: &mut Vec<Mountpoint>) {
    if let Some(path) = str_of(v, "mountpoint") {
        out.push(Mountpoint {
            path: path.to_string(),
            label: str_of(v, "label").map(str::to_string),
        });
    }
    for child in v
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_mounts(child, out);
    }
}

pub fn list() -> Result<Vec<Drive>> {
    let out = run("lsblk", &["--json", "--bytes", "--output", COLUMNS])?;
    parse(&out)
}

fn parse(json: &[u8]) -> Result<Vec<Drive>> {
    let root: Value = serde_json::from_slice(json).map_err(|e| Error::Parse {
        what: "lsblk output".into(),
        message: e.to_string(),
    })?;
    let devices = root
        .get("blockdevices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut drives = Vec::new();
    for dev in &devices {
        let ty = str_of(dev, "type").unwrap_or("");
        let size = size_of(dev).filter(|s| *s > 0);
        // Skip partitions, optical/zram/etc, and empty loop devices / card readers.
        if !(ty == "disk" || ty == "loop") || size.is_none() {
            continue;
        }
        let name = str_of(dev, "kname")
            .or_else(|| str_of(dev, "name"))
            .unwrap_or_default();
        if name.starts_with("zram") {
            continue;
        }
        let mut mountpoints = Vec::new();
        collect_mounts(dev, &mut mountpoints);

        let tran = str_of(dev, "tran").map(str::to_string);
        let removable = flag(dev, "rm") || flag(dev, "hotplug");
        let is_virtual = ty == "loop";
        let hosts_os = mountpoints
            .iter()
            .any(|m| SYSTEM_MOUNTS.contains(&m.path.as_str()));
        let description = [str_of(dev, "vendor"), str_of(dev, "model")]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let device = format!("/dev/{name}");

        drives.push(Drive {
            raw: device.clone(),
            device,
            description: if description.is_empty() {
                name.to_string()
            } else {
                description
            },
            size,
            mountpoints,
            is_usb: tran.as_deref() == Some("usb"),
            bus_type: tran,
            is_system: hosts_os || (!removable && !is_virtual),
            is_removable: removable,
            is_read_only: flag(dev, "ro"),
            is_virtual,
        });
    }
    Ok(drives)
}

pub fn unmount(drive: &Drive) -> Result<()> {
    // Deepest mounts first.
    let mut paths: Vec<&str> = drive
        .mountpoints
        .iter()
        .map(|m| m.path.as_str())
        .filter(|p| p.starts_with('/'))
        .collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for path in paths {
        let c = CString::new(path).map_err(|e| Error::Unmount {
            path: path.into(),
            source: e.into(),
        })?;
        unmount_one(path, &c)?;
    }
    Ok(())
}

/// How long to keep retrying while something holds the mount busy. File
/// indexers and thumbnailers usually let go within a second or two.
const BUSY_RETRIES: u32 = 10;
const BUSY_DELAY: Duration = Duration::from_millis(300);

fn unmount_one(path: &str, c: &CString) -> Result<()> {
    for attempt in 0..=BUSY_RETRIES {
        // SAFETY: valid NUL-terminated path.
        if unsafe { libc::umount2(c.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINVAL) => return Ok(()), // not mounted any more
            Some(libc::EBUSY) if attempt < BUSY_RETRIES => thread::sleep(BUSY_DELAY),
            Some(libc::EBUSY) => {
                return Err(Error::Unmount {
                    path: path.into(),
                    source: busy_error(path),
                });
            }
            _ => {
                return Err(Error::Unmount {
                    path: path.into(),
                    source: err,
                });
            }
        }
    }
    unreachable!("the last attempt always returns")
}

/// An EBUSY error that says who is using the mount, so the user can close it
/// (typically a file manager window showing the drive).
fn busy_error(mount: &str) -> std::io::Error {
    let holders = holders_of(Path::new(mount));
    let who = if holders.is_empty() {
        "another program".to_string()
    } else {
        holders
            .iter()
            .take(3)
            .map(|(pid, name)| format!("{name} (pid {pid})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    std::io::Error::new(
        std::io::ErrorKind::ResourceBusy,
        format!(
            "the drive is in use by {who}. Close any windows or programs using it, \
             such as a file manager showing the drive, and try again"
        ),
    )
}

/// Processes with a cwd, root, or open file under `mount`, like `fuser -m`
/// (only complete when running as root).
fn holders_of(mount: &Path) -> Vec<(u32, String)> {
    let under = |p: &Path| p.starts_with(mount);
    let mut out = Vec::new();
    let Ok(procs) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in procs.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let dir = entry.path();
        let mut holds = ["cwd", "root"]
            .iter()
            .any(|l| fs::read_link(dir.join(l)).is_ok_and(|p| under(&p)));
        if !holds && let Ok(fds) = fs::read_dir(dir.join("fd")) {
            holds = fds
                .flatten()
                .any(|fd| fs::read_link(fd.path()).is_ok_and(|p| under(&p)));
        }
        if holds {
            let name = fs::read_to_string(dir.join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".into());
            out.push((pid, name));
        }
    }
    out
}

pub fn eject(drive: &Drive) -> Result<()> {
    // Ask the kernel to re-read the new partition table (BLKRRPART).
    const BLKRRPART: libc::c_ulong = 0x125f;
    let file = File::open(&drive.device).map_err(|source| Error::Spawn {
        command: format!("open {}", drive.device),
        source,
    })?;
    // SAFETY: BLKRRPART takes no argument.
    unsafe { libc::ioctl(file.as_raw_fd(), BLKRRPART as _) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_processes_holding_a_path() {
        let dir = std::env::temp_dir().join(format!("etcher-holders-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let _open = File::create(dir.join("held")).unwrap();
        let me = std::process::id();
        assert!(holders_of(&dir).iter().any(|(pid, _)| *pid == me));
        let other = dir.with_extension("other");
        assert!(!holders_of(&other).iter().any(|(pid, _)| *pid == me));
        let msg = busy_error(dir.to_str().unwrap()).to_string();
        assert!(msg.contains(&format!("(pid {me})")), "{msg}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_lsblk() {
        let json = br#"{"blockdevices":[
          {"name":"sda","kname":"sda","type":"disk","size":500107862016,"model":"Samsung SSD","vendor":"ATA     ","tran":"sata","rm":false,"ro":false,"hotplug":false,"mountpoint":null,"label":null,
           "children":[{"name":"sda1","kname":"sda1","type":"part","size":1,"mountpoint":"/","label":"root"}]},
          {"name":"sdb","kname":"sdb","type":"disk","size":"31914983424","model":"Ultra","vendor":"SanDisk","tran":"usb","rm":"1","ro":"0","hotplug":"1","mountpoint":null,"label":null,
           "children":[{"name":"sdb1","kname":"sdb1","type":"part","size":1,"mountpoint":"/media/u/BOOT","label":"BOOT"}]},
          {"name":"sdc","kname":"sdc","type":"disk","size":0,"tran":"usb","rm":true}
        ]}"#;
        let d = parse(json).unwrap();
        assert_eq!(d.len(), 2);
        assert!(d[0].is_system);
        assert_eq!(d[0].description, "ATA Samsung SSD");
        assert!(!d[1].is_system && d[1].is_usb && d[1].is_removable);
        assert_eq!(d[1].size, Some(31914983424));
        assert_eq!(d[1].mountpoints[0].path, "/media/u/BOOT");
    }
}
