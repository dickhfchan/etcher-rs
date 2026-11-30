//! Drive/image compatibility checks, ported from Etcher's
//! `lib/shared/drive-constraints.ts`.

use std::path::{Path, PathBuf};

use etcher_drives::Drive;

use crate::source::SourceInfo;

/// Drives above this size get a "are you sure?" warning (128 GB).
pub const LARGE_DRIVE_SIZE: u64 = 128_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Read-only / write-protected media.
    Locked,
    /// Looks like a drive the OS runs from.
    System,
    /// The selected image lives on this drive.
    ContainsImage,
    /// Larger than 128 GB: possibly not the SD card / USB stick you meant.
    Large,
    /// Smaller than the image.
    TooSmall,
    /// Smaller than the image's recommended drive size.
    SizeNotRecommended,
}

impl Status {
    pub fn severity(self) -> Severity {
        match self {
            Status::Locked | Status::ContainsImage | Status::TooSmall => Severity::Error,
            Status::System | Status::Large | Status::SizeNotRecommended => Severity::Warning,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Status::Locked => "This drive is locked (read-only)",
            Status::System => {
                "This looks like a system drive: flashing it may make your computer unbootable"
            }
            Status::ContainsImage => "This drive contains the image you're trying to flash",
            Status::Large => "This drive is larger than 128 GB. Make sure it's the one you meant",
            Status::TooSmall => "This drive is too small for the image",
            Status::SizeNotRecommended => "This drive is smaller than the image's recommended size",
        }
    }
}

/// What the checks need to know about the image.
#[derive(Debug, Clone, Default)]
pub struct ImageRequirements {
    pub path: Option<PathBuf>,
    pub size: Option<u64>,
    pub size_estimated: bool,
    pub compressed_size: Option<u64>,
    pub recommended_drive_size: Option<u64>,
}

impl From<&SourceInfo> for ImageRequirements {
    fn from(info: &SourceInfo) -> Self {
        Self {
            path: info.location.path().map(Path::to_path_buf),
            size: info.size,
            size_estimated: info.size_estimated,
            compressed_size: info.compressed_size,
            recommended_drive_size: None,
        }
    }
}

pub fn is_source_drive(drive: &Drive, image: &ImageRequirements) -> bool {
    let Some(path) = &image.path else {
        return false;
    };
    let path = path.canonicalize().unwrap_or_else(|_| path.clone());
    drive
        .mountpoints
        .iter()
        .any(|m| path.starts_with(Path::new(&m.path)))
}

pub fn is_drive_large_enough(drive: &Drive, image: &ImageRequirements) -> bool {
    let drive_size = drive.size.unwrap_or(0);
    if image.size_estimated {
        // The final size is a guess, but it can't be smaller than the
        // compressed file; if even that doesn't fit, refuse. Otherwise allow
        // and let the writer report running out of space.
        return drive_size >= image.compressed_size.unwrap_or(0);
    }
    drive_size >= image.size.unwrap_or(0)
}

pub fn is_drive_size_recommended(drive: &Drive, image: &ImageRequirements) -> bool {
    drive.size.unwrap_or(0) >= image.recommended_drive_size.unwrap_or(0)
}

pub fn is_drive_size_large(drive: &Drive) -> bool {
    drive.size.unwrap_or(0) > LARGE_DRIVE_SIZE
}

/// All compatibility statuses for flashing `image` onto `drive`, in the
/// same order Etcher's GUI reports them.
pub fn statuses(drive: &Drive, image: Option<&ImageRequirements>) -> Vec<Status> {
    let mut out = Vec::new();
    if drive.is_read_only {
        out.push(Status::Locked);
    }
    if let Some(image) = image {
        if !is_drive_large_enough(drive, image) {
            out.push(Status::TooSmall);
        } else {
            if is_source_drive(drive, image) {
                out.push(Status::ContainsImage);
            }
            if !is_drive_size_recommended(drive, image) {
                out.push(Status::SizeNotRecommended);
            }
        }
    }
    if drive.is_system {
        out.push(Status::System);
    }
    if is_drive_size_large(drive) {
        out.push(Status::Large);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use etcher_drives::Mountpoint;

    fn drive(size: u64) -> Drive {
        Drive {
            device: "/dev/disk9".into(),
            raw: "/dev/rdisk9".into(),
            description: "Test".into(),
            size: Some(size),
            mountpoints: vec![],
            bus_type: Some("USB".into()),
            is_system: false,
            is_removable: true,
            is_read_only: false,
            is_virtual: false,
            is_usb: true,
        }
    }

    fn image(size: u64) -> ImageRequirements {
        ImageRequirements {
            size: Some(size),
            compressed_size: Some(size),
            ..Default::default()
        }
    }

    #[test]
    fn fine_drive_has_no_statuses() {
        assert!(statuses(&drive(32_000_000_000), Some(&image(4_000_000_000))).is_empty());
    }

    #[test]
    fn too_small() {
        assert_eq!(
            statuses(&drive(1_000), Some(&image(2_000))),
            vec![Status::TooSmall]
        );
    }

    #[test]
    fn estimated_size_uses_compressed_size() {
        let img = ImageRequirements {
            size: Some(10_000),
            size_estimated: true,
            compressed_size: Some(500),
            ..Default::default()
        };
        assert!(is_drive_large_enough(&drive(1_000), &img));
        assert!(!is_drive_large_enough(&drive(400), &img));
    }

    #[test]
    fn locked_system_large() {
        let mut d = drive(256_000_000_000);
        d.is_read_only = true;
        d.is_system = true;
        assert_eq!(
            statuses(&d, None),
            vec![Status::Locked, Status::System, Status::Large]
        );
    }

    #[test]
    fn contains_image() {
        let mut d = drive(32_000_000_000);
        d.mountpoints = vec![Mountpoint {
            path: "/Volumes/USB".into(),
            label: None,
        }];
        let mut img = image(1_000);
        img.path = Some("/Volumes/USB/images/os.img".into());
        assert_eq!(statuses(&d, Some(&img)), vec![Status::ContainsImage]);
        img.path = Some("/Volumes/USB2/os.img".into());
        assert!(statuses(&d, Some(&img)).is_empty());
    }
}
