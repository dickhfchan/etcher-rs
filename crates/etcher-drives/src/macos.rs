//! macOS drive listing via `diskutil -plist`.

use std::collections::HashMap;

use plist::{Dictionary, Value};

use crate::{Drive, Error, Mountpoint, Result, run};

fn plist_cmd(args: &[&str]) -> Result<Dictionary> {
    let out = run("diskutil", args)?;
    Value::from_reader_xml(out.as_slice())
        .ok()
        .and_then(Value::into_dictionary)
        .ok_or_else(|| Error::Parse {
            what: format!("diskutil {}", args.join(" ")),
            message: "not a plist dictionary".into(),
        })
}

fn s<'a>(d: &'a Dictionary, k: &str) -> Option<&'a str> {
    d.get(k).and_then(Value::as_string)
}

fn b(d: &Dictionary, k: &str) -> Option<bool> {
    d.get(k).and_then(Value::as_boolean)
}

fn u(d: &Dictionary, k: &str) -> Option<u64> {
    d.get(k).and_then(Value::as_unsigned_integer)
}

fn dicts<'a>(d: &'a Dictionary, k: &str) -> impl Iterator<Item = &'a Dictionary> {
    d.get(k)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
}

/// Strip a partition suffix: `disk0s2` -> `disk0`.
fn whole_disk(id: &str) -> &str {
    match id.strip_prefix("disk").and_then(|rest| rest.find('s')) {
        Some(i) => &id[..4 + i],
        None => id,
    }
}

fn mounts_of(entry: &Dictionary) -> Vec<Mountpoint> {
    let mut out = Vec::new();
    let mut push = |d: &Dictionary| {
        if let Some(path) = s(d, "MountPoint") {
            out.push(Mountpoint {
                path: path.to_string(),
                label: s(d, "VolumeName").map(str::to_string),
            });
        }
        for snap in dicts(d, "MountedSnapshots") {
            if let Some(path) = s(snap, "SnapshotMountPoint") {
                out.push(Mountpoint {
                    path: path.to_string(),
                    label: s(d, "VolumeName").map(str::to_string),
                });
            }
        }
    };
    push(entry);
    for p in dicts(entry, "Partitions").chain(dicts(entry, "APFSVolumes")) {
        push(p);
    }
    out
}

pub fn list() -> Result<Vec<Drive>> {
    let listing = plist_cmd(&["list", "-plist"])?;

    // Synthesized APFS containers aren't flash targets; attribute their
    // mountpoints to the physical disk that backs them instead.
    let mut extra_mounts: HashMap<String, Vec<Mountpoint>> = HashMap::new();
    let mut physical = Vec::new();
    for entry in dicts(&listing, "AllDisksAndPartitions") {
        let Some(id) = s(entry, "DeviceIdentifier") else {
            continue;
        };
        let stores: Vec<&str> = dicts(entry, "APFSPhysicalStores")
            .filter_map(|st| s(st, "DeviceIdentifier"))
            .collect();
        if stores.is_empty() {
            physical.push((id.to_string(), mounts_of(entry)));
        } else {
            for store in stores {
                extra_mounts
                    .entry(whole_disk(store).to_string())
                    .or_default()
                    .extend(mounts_of(entry));
            }
        }
    }

    let mut drives = Vec::new();
    for (id, mut mountpoints) in physical {
        let info = plist_cmd(&["info", "-plist", &id])?;
        mountpoints.extend(extra_mounts.remove(&id).unwrap_or_default());

        let internal = b(&info, "Internal").unwrap_or(false);
        let removable = b(&info, "RemovableMedia").unwrap_or(false)
            || b(&info, "Ejectable").unwrap_or(false)
            || b(&info, "RemovableMediaOrExternalDevice").unwrap_or(false);
        let bus = s(&info, "BusProtocol").map(str::to_string);
        let is_virtual = s(&info, "VirtualOrPhysical") == Some("Virtual")
            || bus.as_deref() == Some("Disk Image");
        let hosts_os = mountpoints
            .iter()
            .any(|m| m.path == "/" || m.path.starts_with("/System/Volumes/"));
        let description = s(&info, "MediaName")
            .or_else(|| s(&info, "IORegistryEntryName"))
            .unwrap_or("Unknown")
            .trim()
            .to_string();

        drives.push(Drive {
            device: format!("/dev/{id}"),
            raw: format!("/dev/r{id}"),
            description,
            size: u(&info, "TotalSize").or_else(|| u(&info, "Size")),
            mountpoints,
            is_usb: bus.as_deref() == Some("USB"),
            bus_type: bus,
            is_system: hosts_os || (internal && !removable && !is_virtual),
            is_removable: removable,
            is_read_only: !b(&info, "WritableMedia").unwrap_or(true),
            is_virtual,
        });
    }
    Ok(drives)
}

pub fn unmount(drive: &Drive) -> Result<()> {
    run("diskutil", &["unmountDisk", &drive.device]).map(|_| ())
}

pub fn eject(drive: &Drive) -> Result<()> {
    run("diskutil", &["eject", &drive.device]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::whole_disk;

    #[test]
    fn whole_disk_strips_slice() {
        assert_eq!(whole_disk("disk0s2"), "disk0");
        assert_eq!(whole_disk("disk12s10"), "disk12");
        assert_eq!(whole_disk("disk3"), "disk3");
    }
}
