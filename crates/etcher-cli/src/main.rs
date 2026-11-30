//! `etcher`: flash OS images to SD cards and USB drives, safely.

use std::collections::HashSet;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use etcher_core::constraints::{self, ImageRequirements, Severity, Status};
use etcher_core::device::{self, TargetKind};
use etcher_core::source::{Location, SourceInfo};
use etcher_core::writer::{self, Control, FlashOptions, TargetPhase, Verification};
use etcher_core::{Error as CoreError, partitions, source};
use etcher_drives::Drive;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

#[derive(Parser)]
#[command(
    name = "etcher",
    version,
    about = "Flash OS images to SD cards and USB drives, safely"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List drives you can flash to
    List {
        /// Include system and virtual drives
        #[arg(long)]
        all: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show what's inside an image (compression, size, partitions)
    Info {
        /// Image file or http(s):// URL
        image: String,
        #[arg(long)]
        json: bool,
    },
    /// Write an image to one or more drives (or image files) at once and verify them
    Flash {
        /// Image file or http(s):// URL
        image: String,
        /// Drives (e.g. disk4, /dev/sdb) and/or output file paths; all are written at once
        #[arg(required = true, num_args = 1..)]
        targets: Vec<String>,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Skip reading the drive back to verify
        #[arg(long)]
        no_verify: bool,
        /// Allow flashing a drive that looks like a system drive
        #[arg(long)]
        allow_system: bool,
        /// Allow drives larger than 128 GB without the extra warning prompt
        #[arg(long)]
        allow_large: bool,
        /// Don't eject the drive when done
        #[arg(long)]
        no_eject: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::List { all, json } => cmd_list(all, json),
        Command::Info { image, json } => cmd_info(&image, json),
        Command::Flash {
            image,
            targets,
            yes,
            no_verify,
            allow_system,
            allow_large,
            no_eject,
        } => cmd_flash(FlashArgs {
            image,
            targets,
            yes,
            no_verify,
            allow_system,
            allow_large,
            no_eject,
        }),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            if e.downcast_ref::<CoreError>()
                .is_some_and(CoreError::is_permission_denied)
            {
                eprintln!("hint: writing to drives needs root; try `sudo etcher ...`");
            }
            ExitCode::FAILURE
        }
    }
}

/// Decimal units, like Etcher's `pretty-bytes`.
fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn drive_flags(d: &Drive) -> String {
    let mut f = Vec::new();
    if d.is_system {
        f.push("system");
    }
    if d.is_virtual {
        f.push("virtual");
    }
    if d.is_read_only {
        f.push("read-only");
    }
    if d.is_usb {
        f.push("usb");
    } else if d.is_removable {
        f.push("removable");
    }
    f.join(",")
}

fn cmd_list(all: bool, json: bool) -> Result<ExitCode> {
    let drives: Vec<Drive> = etcher_drives::list()?
        .into_iter()
        .filter(|d| all || (!d.is_system && !d.is_virtual))
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&drives)?);
        return Ok(ExitCode::SUCCESS);
    }
    if drives.is_empty() {
        println!(
            "No removable drives found.{}",
            if all {
                ""
            } else {
                " (use --all to show system/virtual drives)"
            }
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "{:<14} {:>9}  {:<26} DESCRIPTION",
        "DEVICE", "SIZE", "FLAGS"
    );
    for d in &drives {
        let mut mounts: Vec<&str> = d.mountpoints.iter().map(|m| m.path.as_str()).collect();
        mounts.dedup();
        println!(
            "{:<14} {:>9}  {:<26} {}{}",
            d.device,
            d.size.map(human).unwrap_or_else(|| "?".into()),
            drive_flags(d),
            d.description,
            if mounts.is_empty() {
                String::new()
            } else {
                format!("  [{}]", mounts.join(", "))
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_info(image: &str, json: bool) -> Result<ExitCode> {
    let location = Location::parse(image);
    let src = source::open(&location)?;
    let info = src.info.clone();
    drop(src);
    let head = source::read_head(&location, 1 << 20)?;
    let table = partitions::parse(&head);

    if json {
        let parts: Vec<_> = table
            .iter()
            .flat_map(|t| &t.partitions)
            .map(|p| {
                serde_json::json!({
                    "index": p.index, "type": p.type_id, "name": p.name,
                    "offset": p.offset, "size": p.size, "bootable": p.bootable,
                })
            })
            .collect();
        let v = serde_json::json!({
            "location": info.location.to_string(), "compression": info.compression.name(),
            "compressedSize": info.compressed_size, "size": info.size,
            "isSizeEstimated": info.size_estimated, "innerName": info.inner_name,
            "partitionTable": table.as_ref().map(|t| format!("{:?}", t.kind).to_lowercase()),
            "partitions": parts,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(ExitCode::SUCCESS);
    }

    println!("Image:       {}", info.location);
    if let Some(inner) = &info.inner_name {
        println!("Entry:       {inner}");
    }
    println!("Compression: {}", info.compression.name());
    println!(
        "File size:   {}",
        info.compressed_size
            .map(human)
            .unwrap_or_else(|| "unknown".into())
    );
    println!("Image size:  {}", describe_size(&info));
    match table {
        None => println!("Partitions:  none found (no MBR/GPT)"),
        Some(t) => {
            println!("Partitions:  {:?}", t.kind);
            for p in t.partitions {
                println!(
                    "  {:>2}  {:<38} {:>9}  @ {:<10}{}{}",
                    p.index,
                    p.type_id,
                    human(p.size),
                    p.offset,
                    p.name.map(|n| format!("  {n}")).unwrap_or_default(),
                    if p.bootable { "  (boot)" } else { "" }
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn describe_size(info: &SourceInfo) -> String {
    match info.size {
        Some(s) if info.size_estimated => format!("~{} (estimated)", human(s)),
        Some(s) => human(s),
        None => "unknown until decompressed".into(),
    }
}

struct FlashArgs {
    image: String,
    targets: Vec<String>,
    yes: bool,
    no_verify: bool,
    allow_system: bool,
    allow_large: bool,
    no_eject: bool,
}

fn confirm(prompt: &str, expected: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("refusing to flash without confirmation on a non-interactive terminal; pass --yes");
    }
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim() == expected)
}

/// A resolved write target.
enum Target {
    Drive(Drive),
    File(PathBuf),
}

impl Target {
    /// Path the writer opens (raw node for drives).
    fn write_path(&self) -> PathBuf {
        match self {
            Target::Drive(d) => PathBuf::from(&d.raw),
            Target::File(p) => p.clone(),
        }
    }

    /// Identity for duplicate detection.
    fn key(&self) -> String {
        match self {
            Target::Drive(d) => d.device.clone(),
            Target::File(p) => {
                // Canonicalise the parent (the file may not exist yet).
                let parent = p
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let parent = parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf());
                parent
                    .join(p.file_name().unwrap_or_default())
                    .display()
                    .to_string()
            }
        }
    }

    fn label(&self) -> String {
        match self {
            Target::Drive(d) => d.device.clone(),
            Target::File(p) => p.display().to_string(),
        }
    }
}

/// `/dev/...` and bare names matching a drive (`disk4`, `sdb`) are drives;
/// anything else must be a regular file (never a device via a relative path).
fn resolve_target(name: &str, drives: &[Drive], image: Option<&Path>) -> Result<Target> {
    let names_drive = !name.contains('/') && etcher_drives::find(drives, name).is_some();
    if name.starts_with("/dev/") || names_drive {
        return match etcher_drives::find(drives, name) {
            Some(d) => Ok(Target::Drive(d.clone())),
            None => bail!(
                "{name} is not a whole drive etcher knows about (partitions like disk4s1/sdb1 aren't allowed). \
                 Run `etcher list --all` to see drives."
            ),
        };
    }
    let path = PathBuf::from(name);
    if device::target_kind(&path).with_context(|| format!("inspecting {name}"))? != TargetKind::File
    {
        bail!("{name} is a device; refer to drives as /dev/... or by name (e.g. disk4)");
    }
    if let Some(image) = image {
        let same = path
            .canonicalize()
            .ok()
            .zip(image.canonicalize().ok())
            .is_some_and(|(a, b)| a == b);
        if same {
            bail!("{name} is the image itself");
        }
    }
    Ok(Target::File(path))
}

/// Print compatibility statuses for a drive; returns false if it's blocked.
fn check_drive(drive: &Drive, reqs: &ImageRequirements, args: &FlashArgs) -> bool {
    let mut ok = true;
    for s in constraints::statuses(drive, Some(reqs)) {
        let overridden = match s {
            Status::System => args.allow_system,
            Status::Large => args.allow_large,
            _ => false,
        };
        let level = match (s.severity(), overridden) {
            (Severity::Error, _) => {
                ok = false;
                "error"
            }
            (Severity::Warning, true) => "warning (overridden)",
            (Severity::Warning, false) if s == Status::System => {
                ok = false;
                "error (pass --allow-system to override)"
            }
            (Severity::Warning, false) => "warning",
        };
        eprintln!("{level}: {}: {}", drive.device, s.message());
    }
    ok
}

fn cmd_flash(args: FlashArgs) -> Result<ExitCode> {
    let location = Location::parse(&args.image);
    let src = source::open(&location)?;
    let info = src.info.clone();
    let reqs = ImageRequirements::from(&info);

    // Resolve and sanity-check every target before touching any of them.
    let drives = if args
        .targets
        .iter()
        .any(|t| t.starts_with("/dev/") || !t.contains('/'))
    {
        etcher_drives::list()?
    } else {
        Vec::new()
    };
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for name in &args.targets {
        let t = resolve_target(name, &drives, location.path())?;
        if !seen.insert(t.key()) {
            bail!("{name} is listed more than once");
        }
        targets.push(t);
    }
    let mut blocked = false;
    for t in &targets {
        if let Target::Drive(d) = t {
            blocked |= !check_drive(d, &reqs, &args);
        }
    }
    if blocked {
        return Ok(ExitCode::FAILURE);
    }

    // Summary + confirmation.
    println!(
        "Image:  {} ({}, {})",
        info.location,
        info.compression.name(),
        describe_size(&info)
    );
    let mut overwrites = false;
    for t in &targets {
        match t {
            Target::Drive(d) => println!(
                "Target: {} — {} ({})",
                d.device,
                d.description,
                d.size.map(human).unwrap_or_else(|| "?".into())
            ),
            Target::File(p) => {
                let exists = p.exists();
                overwrites |= exists;
                println!(
                    "Target: {} (image file{})",
                    p.display(),
                    if exists { ", will be overwritten" } else { "" }
                );
            }
        }
    }
    let drive_list: Vec<&Drive> = targets
        .iter()
        .filter_map(|t| {
            if let Target::Drive(d) = t {
                Some(d)
            } else {
                None
            }
        })
        .collect();
    let large_unacknowledged = !args.allow_large
        && drive_list
            .iter()
            .any(|d| constraints::is_drive_size_large(d));
    if !drive_list.is_empty() && (!args.yes || large_unacknowledged) {
        let names: Vec<&str> = drive_list.iter().map(|d| d.device.as_str()).collect();
        println!("ALL DATA ON {} WILL BE ERASED.", names.join(", "));
        let (prompt, expected) = match drive_list.as_slice() {
            [d] => {
                let name = d.device.trim_start_matches("/dev/").to_string();
                (format!("Type the drive name ({name}) to continue: "), name)
            }
            many => (
                format!(
                    "Type the number of drives to erase ({}) to continue: ",
                    many.len()
                ),
                many.len().to_string(),
            ),
        };
        if !confirm(&prompt, &expected)? {
            println!("Aborted.");
            return Ok(ExitCode::FAILURE);
        }
    } else if drive_list.is_empty()
        && overwrites
        && !args.yes
        && !confirm("Type 'yes' to overwrite: ", "yes")?
    {
        println!("Aborted.");
        return Ok(ExitCode::FAILURE);
    }
    for d in &drive_list {
        etcher_drives::unmount(d).with_context(|| format!("unmounting {}", d.device))?;
    }

    // Ctrl-C cancels between chunks.
    let control = Arc::new(Control::default());
    {
        let control = control.clone();
        ctrlc::set_handler(move || control.cancel()).context("installing Ctrl-C handler")?;
    }

    let style = ProgressStyle::with_template(
        "{prefix:<16} {msg:<9} [{bar:32.cyan/blue}] {bytes}/{total_bytes} {decimal_bytes_per_sec} eta {eta}",
    )?
    .progress_chars("=> ");
    let multi = MultiProgress::new();
    let bars: Vec<ProgressBar> = targets
        .iter()
        .map(|t| {
            let bar = multi.add(ProgressBar::new(info.size.unwrap_or(0)));
            bar.set_style(style.clone());
            bar.set_prefix(t.label());
            bar.set_message("Waiting");
            bar.enable_steady_tick(Duration::from_millis(200));
            bar
        })
        .collect();
    let mut shown = vec![TargetPhase::Pending; targets.len()];

    let paths: Vec<PathBuf> = targets.iter().map(Target::write_path).collect();
    let opts = FlashOptions {
        verify: !args.no_verify,
        ..Default::default()
    };
    let result = writer::flash_multi(src, &paths, &opts, &control, |p| {
        for ((state, bar), shown) in p.targets.iter().zip(&bars).zip(shown.iter_mut()) {
            if state.phase != *shown {
                *shown = state.phase;
                match state.phase {
                    TargetPhase::Flashing => bar.set_message("Flashing"),
                    TargetPhase::Verifying => {
                        bar.reset(); // restart speed/eta for the new phase
                        bar.set_message("Verifying");
                    }
                    TargetPhase::Done => bar.finish_with_message("Done"),
                    TargetPhase::Failed => bar.abandon_with_message("Failed"),
                    TargetPhase::Pending => {}
                }
            }
            if matches!(state.phase, TargetPhase::Flashing | TargetPhase::Verifying) {
                let total = p.total.unwrap_or(0).max(state.bytes);
                if bar.length() != Some(total) {
                    bar.set_length(total);
                }
                bar.set_position(state.bytes);
            }
        }
    });
    for bar in &bars {
        if !bar.is_finished() {
            bar.abandon();
        }
    }
    drop(multi);

    let result = match result {
        Ok(r) => r,
        Err(CoreError::Cancelled) => {
            eprintln!("Cancelled. The targets now hold a partial image and won't boot.");
            return Ok(ExitCode::from(130));
        }
        Err(e) => return Err(e.into()),
    };

    let speed =
        |bytes: u64, t: Duration| human((bytes as f64 / t.as_secs_f64().max(1e-3)) as u64) + "/s";
    println!();
    let mut needs_root_hint = false;
    for (t, r) in targets.iter().zip(&result.targets) {
        match &r.outcome {
            Ok(ok) => {
                let verify = match (ok.verification, ok.verify_time) {
                    (Verification::Verified, Some(vt)) => {
                        format!("verified in {:.1}s", vt.as_secs_f64())
                    }
                    (Verification::Skipped, _) => "verification skipped".into(),
                    _ => "not verified".into(),
                };
                println!(
                    "  ok      {:<16} {} in {:.1}s ({}), {verify}",
                    t.label(),
                    human(ok.bytes_written),
                    ok.write_time.as_secs_f64(),
                    speed(ok.bytes_written, ok.write_time)
                );
            }
            Err(e) => {
                needs_root_hint |= e.is_permission_denied();
                println!("  FAILED  {:<16} {}", t.label(), e.chain());
            }
        }
    }
    println!(
        "Image checksum xxh3:{:016x} ({})",
        result.checksum,
        human(result.bytes_read)
    );
    if needs_root_hint {
        eprintln!("hint: writing to drives needs root; try `sudo etcher ...`");
    }

    if !args.no_eject {
        for (t, r) in targets.iter().zip(&result.targets) {
            if let (Target::Drive(d), Ok(_)) = (t, &r.outcome) {
                match etcher_drives::eject(d) {
                    Ok(()) => println!("{} ejected; you can remove it.", d.device),
                    Err(e) => eprintln!("warning: couldn't eject {}: {e}", d.device),
                }
            }
        }
    }

    if result.failed() == 0 {
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "{} of {} targets failed.",
            result.failed(),
            result.targets.len()
        );
        Ok(ExitCode::FAILURE)
    }
}
