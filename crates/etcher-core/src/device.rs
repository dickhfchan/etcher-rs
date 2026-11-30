//! Opening write targets (raw block devices or plain files) with the right
//! platform flags for unbuffered I/O.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// What kind of thing we're writing to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A block or character device (e.g. /dev/sdb, /dev/rdisk4).
    Device,
    /// A regular file (disk image), created if missing.
    File,
}

pub fn target_kind(path: &Path) -> io::Result<TargetKind> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                let ft = meta.file_type();
                if ft.is_block_device() || ft.is_char_device() {
                    return Ok(TargetKind::Device);
                }
            }
            if meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "target is a directory",
                ));
            }
            Ok(TargetKind::File)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(TargetKind::File),
        Err(e) => Err(e),
    }
}

/// Open a target for writing. Devices are opened without truncation and with
/// the page cache bypassed; files are created/truncated.
pub fn open_for_write(path: &Path, kind: TargetKind) -> io::Result<File> {
    match kind {
        TargetKind::File => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path),
        TargetKind::Device => {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true);
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_DIRECT | libc::O_EXCL);
            }
            let file = opts.open(path)?;
            bypass_cache(&file)?;
            Ok(file)
        }
    }
}

/// Open a target for reading back during verification, bypassing caches so
/// we see what actually landed on the media.
pub fn open_for_verify(path: &Path, kind: TargetKind) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    if kind == TargetKind::Device {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_DIRECT);
    }
    let file = opts.open(path)?;
    if kind == TargetKind::Device {
        bypass_cache(&file)?;
    }
    Ok(file)
}

#[cfg(target_os = "macos")]
fn bypass_cache(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: valid fd; F_NOCACHE takes an int argument.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn bypass_cache(_file: &File) -> io::Result<()> {
    Ok(()) // Linux uses O_DIRECT at open time
}

/// Flush everything to stable storage.
///
/// On macOS `File::sync_all` uses `F_FULLFSYNC`, which raw disk nodes
/// (`/dev/rdiskN`) reject with ENOTTY; fall back to plain `fsync`, and if the
/// device doesn't support that either, there's nothing buffered to flush
/// (raw nodes with F_NOCACHE write straight through).
pub fn sync(file: &File, kind: TargetKind) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if kind == TargetKind::Device && is_unsupported(&e) => {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: valid fd.
                if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
                    let e = io::Error::last_os_error();
                    if !is_unsupported(&e) {
                        return Err(e);
                    }
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn is_unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOTTY | libc::ENOTSUP | libc::EINVAL)
    )
}

/// Capacity of a device in bytes (`None` for files or if unknown).
pub fn capacity(file: &File, kind: TargetKind) -> Option<u64> {
    if kind == TargetKind::File {
        return None;
    }
    platform_capacity(file).filter(|s| *s > 0)
}

#[cfg(target_os = "macos")]
fn platform_capacity(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418; // _IOR('d', 24, u32)
    const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419; // _IOR('d', 25, u64)
    let (mut bs, mut count): (u32, u64) = (0, 0);
    // SAFETY: the ioctls write a u32 / u64 respectively.
    let ok = unsafe {
        libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut bs) == 0
            && libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKCOUNT, &mut count) == 0
    };
    ok.then(|| bs as u64 * count)
}

#[cfg(target_os = "linux")]
fn platform_capacity(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    const BLKGETSIZE64: libc::c_ulong = 0x8008_1272; // _IOR(0x12, 114, size_t)
    let mut size: u64 = 0;
    // SAFETY: ioctl writes a u64 into `size`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64 as _, &mut size) };
    (rc == 0).then_some(size)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_capacity(_file: &File) -> Option<u64> {
    None
}

/// Logical sector size of a device; writes are padded to a multiple of this.
pub fn sector_size(file: &File, kind: TargetKind) -> u64 {
    if kind == TargetKind::File {
        return 1;
    }
    platform_sector_size(file)
        .filter(|s| *s >= 512 && s.is_power_of_two())
        .unwrap_or(512)
}

#[cfg(target_os = "macos")]
fn platform_sector_size(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418; // _IOR('d', 24, u32)
    let mut size: u32 = 0;
    // SAFETY: ioctl writes a u32 into `size`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut size) };
    (rc == 0).then_some(size as u64)
}

#[cfg(target_os = "linux")]
fn platform_sector_size(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    const BLKSSZGET: libc::c_ulong = 0x1268; // _IO(0x12, 104)
    let mut size: libc::c_int = 0;
    // SAFETY: ioctl writes an int into `size`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET as _, &mut size) };
    (rc == 0).then_some(size as u64)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_sector_size(_file: &File) -> Option<u64> {
    None
}
