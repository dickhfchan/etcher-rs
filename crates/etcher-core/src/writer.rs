//! Stream an image onto one or more targets at once, then read each target
//! back and verify it.
//!
//! ```text
//!                 ┌── bounded queue ──▶ writer thread ──▶ /dev/rdisk4
//!  source ──▶ reader thread ──────────▶ writer thread ──▶ /dev/rdisk5
//!   (decompress,   └── bounded queue ──▶ writer thread ──▶ out.img
//!    hash)
//! ```
//!
//! The reader decompresses each chunk once and shares it (`Arc`) with every
//! target. Chunks come from a fixed pool and go back to it when the last
//! writer is done with them, so memory use is capped and the slowest drive
//! sets the pace. A target that fails drops out without stopping the others.

use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use xxhash_rust::xxh3::Xxh3;

use crate::aligned::{ALIGNMENT, AlignedBuf};
use crate::device::{self, TargetKind};
use crate::error::{Error, Result, io_ctx};
use crate::source::{Source, read_up_to};

#[derive(Debug, Clone)]
pub struct FlashOptions {
    /// Read each target back after writing and compare checksums.
    pub verify: bool,
    /// I/O chunk size in bytes (rounded up to a multiple of 4 KiB).
    pub chunk_size: usize,
    /// Chunks in flight; `None` picks one from the number of targets.
    pub buffers: Option<usize>,
}

impl Default for FlashOptions {
    fn default() -> Self {
        Self {
            verify: true,
            chunk_size: 4 << 20,
            buffers: None,
        }
    }
}

impl FlashOptions {
    /// Like Etcher's `2 + (n - 1) * 32` (capped), scaled for 4 MiB chunks:
    /// more targets need more slack so one stalled drive doesn't starve the rest.
    fn buffer_count(&self, targets: usize) -> usize {
        self.buffers
            .unwrap_or(4 + 8 * targets.saturating_sub(1))
            .clamp(2, 64)
    }
}

/// Lets another thread steer a running flash.
#[derive(Debug, Default)]
pub struct Control {
    /// Stop everything as soon as possible.
    pub cancel: AtomicBool,
    /// Finish verification early, reporting `Verification::Skipped`
    /// (Etcher's "Skip" button).
    pub skip_verify: AtomicBool,
}

impl Control {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub fn skip_verify(&self) {
        self.skip_verify.store(true, Ordering::Relaxed);
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPhase {
    Pending,
    Flashing,
    Verifying,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
pub struct TargetState {
    pub path: PathBuf,
    pub phase: TargetPhase,
    /// Bytes processed in the current phase.
    pub bytes: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MultiProgress {
    /// Image size: estimated up front, exact once the source is fully read.
    pub total: Option<u64>,
    pub total_estimated: bool,
    /// Decompressed bytes read from the source so far.
    pub read: u64,
    /// Raw (compressed) bytes consumed from the file / download so far.
    pub raw_read: u64,
    /// Size of the raw file / download, if known.
    pub compressed_size: Option<u64>,
    pub targets: Vec<TargetState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    Verified,
    /// Stopped early through `Control::skip_verify`.
    Skipped,
    /// `FlashOptions::verify` was false.
    Disabled,
}

#[derive(Debug, Clone)]
pub struct TargetSuccess {
    /// Image bytes written (excluding sector padding).
    pub bytes_written: u64,
    pub verification: Verification,
    pub write_time: Duration,
    pub verify_time: Option<Duration>,
}

#[derive(Debug)]
pub struct TargetResult {
    pub path: PathBuf,
    pub outcome: Result<TargetSuccess>,
}

#[derive(Debug)]
pub struct MultiResult {
    /// Decompressed image size.
    pub bytes_read: u64,
    /// xxh3-64 of the image bytes.
    pub checksum: u64,
    pub targets: Vec<TargetResult>,
}

impl MultiResult {
    pub fn succeeded(&self) -> usize {
        self.targets.iter().filter(|t| t.outcome.is_ok()).count()
    }
    pub fn failed(&self) -> usize {
        self.targets.len() - self.succeeded()
    }
}

/// A decompressed chunk shared by all writers. When the last `Arc` is
/// dropped, the buffer goes back to the pool.
struct Chunk {
    buf: Option<AlignedBuf>,
    len: usize,
    pool: Sender<AlignedBuf>,
}

impl Chunk {
    fn data(&self) -> &[u8] {
        self.buf.as_ref().expect("buffer present until drop")
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            let _ = self.pool.send(buf);
        }
    }
}

enum Msg {
    Data(Arc<Chunk>),
    /// The source is exhausted: total length and checksum.
    End {
        len: u64,
        checksum: u64,
    },
}

enum Event {
    Read(u64),
    SourceDone(u64),
    Phase(usize, TargetPhase),
    Bytes(usize, u64),
    Failed(usize, String),
}

/// Write `source` to every path in `targets` at once.
///
/// Returns `Err` only if the whole operation failed (cancelled, or the
/// source couldn't be read); per-target failures are in `MultiResult`.
pub fn flash_multi(
    source: Source,
    targets: &[PathBuf],
    opts: &FlashOptions,
    control: &Control,
    mut on_progress: impl FnMut(&MultiProgress),
) -> Result<MultiResult> {
    assert!(!targets.is_empty(), "flash_multi needs at least one target");

    let mut progress = MultiProgress {
        total: source.info.size,
        total_estimated: source.info.size_estimated,
        read: 0,
        raw_read: 0,
        compressed_size: source.info.compressed_size,
        targets: targets
            .iter()
            .map(|p| TargetState {
                path: p.clone(),
                phase: TargetPhase::Pending,
                bytes: 0,
                error: None,
            })
            .collect(),
    };

    // Chunk length is a multiple of 4 KiB, so every chunk except the last is
    // a whole number of sectors for any sector size up to 4 KiB.
    let chunk_len = opts.chunk_size.max(ALIGNMENT).next_multiple_of(ALIGNMENT);
    let buffers = opts.buffer_count(targets.len());
    let (pool_tx, pool_rx) = channel();
    for _ in 0..buffers {
        pool_tx
            .send(AlignedBuf::new(chunk_len))
            .expect("pool receiver alive");
    }

    let (ev_tx, ev_rx) = channel::<Event>();

    thread::scope(|scope| {
        let mut queues = Vec::with_capacity(targets.len());
        let mut writers = Vec::with_capacity(targets.len());
        for (idx, path) in targets.iter().enumerate() {
            let (tx, rx) = sync_channel::<Msg>(buffers);
            queues.push(Some(tx));
            let ev = ev_tx.clone();
            writers.push(scope.spawn(move || {
                let r = write_target(idx, path, rx, chunk_len, opts, control, &ev);
                match &r {
                    Ok(_) => {
                        let _ = ev.send(Event::Phase(idx, TargetPhase::Done));
                    }
                    Err(e) => {
                        let _ = ev.send(Event::Failed(idx, e.to_string()));
                    }
                }
                r
            }));
        }

        let ev = ev_tx.clone();
        let raw_read = source.raw_read.clone();
        let reader = source.reader;
        let reader =
            scope.spawn(move || read_source(reader, pool_rx, pool_tx, queues, control, &ev));
        drop(ev_tx); // the loop below ends once every thread has exited

        for event in ev_rx {
            match event {
                Event::Read(n) => progress.read = n,
                Event::SourceDone(n) => {
                    progress.read = n;
                    progress.total = Some(n);
                    progress.total_estimated = false;
                }
                Event::Phase(i, phase) => {
                    progress.targets[i].phase = phase;
                    if phase != TargetPhase::Done {
                        progress.targets[i].bytes = 0;
                    }
                }
                Event::Bytes(i, n) => progress.targets[i].bytes = n,
                Event::Failed(i, msg) => {
                    progress.targets[i].phase = TargetPhase::Failed;
                    progress.targets[i].error = Some(msg);
                }
            }
            progress.raw_read = raw_read.load(Ordering::Relaxed);
            on_progress(&progress);
        }

        let source_result = reader.join().expect("reader thread panicked");
        let results: Vec<Result<TargetSuccess>> = writers
            .into_iter()
            .map(|w| w.join().expect("writer thread panicked"))
            .collect();

        if control.cancelled() {
            return Err(Error::Cancelled);
        }
        let (bytes_read, checksum) = source_result?;
        Ok(MultiResult {
            bytes_read,
            checksum,
            targets: targets
                .iter()
                .zip(results)
                .map(|(path, outcome)| TargetResult {
                    path: path.clone(),
                    outcome,
                })
                .collect(),
        })
    })
}

/// Reader thread: decompress, hash, and fan chunks out to every live writer.
fn read_source(
    mut reader: Box<dyn io::Read + Send>,
    pool_rx: Receiver<AlignedBuf>,
    pool_tx: Sender<AlignedBuf>,
    mut queues: Vec<Option<SyncSender<Msg>>>,
    control: &Control,
    ev: &Sender<Event>,
) -> Result<(u64, u64)> {
    let mut hasher = Xxh3::new();
    let mut total: u64 = 0;
    loop {
        if control.cancelled() {
            return Err(Error::Cancelled);
        }
        if queues.iter().all(Option::is_none) {
            // Every target failed; no point decompressing the rest.
            return Ok((total, hasher.digest()));
        }
        let mut buf = pool_rx.recv().expect("pool sender held by reader");
        let n = read_up_to(&mut reader, &mut buf).map_err(io_ctx("reading/decompressing image"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
        let eof = n < buf.len();
        if eof {
            buf[n..].fill(0); // sector padding for the final write must be zeros
        }

        let chunk = Arc::new(Chunk {
            buf: Some(buf),
            len: n,
            pool: pool_tx.clone(),
        });
        for q in queues.iter_mut() {
            if let Some(tx) = q
                && tx.send(Msg::Data(chunk.clone())).is_err()
            {
                *q = None; // that writer failed and hung up
            }
        }
        drop(chunk);
        let _ = ev.send(Event::Read(total));
        if eof {
            break;
        }
    }
    let checksum = hasher.digest();
    let _ = ev.send(Event::SourceDone(total));
    for tx in queues.into_iter().flatten() {
        let _ = tx.send(Msg::End {
            len: total,
            checksum,
        });
    }
    Ok((total, checksum))
}

/// Writer thread for one target: write every chunk, sync, then verify.
fn write_target(
    idx: usize,
    target: &Path,
    rx: Receiver<Msg>,
    chunk_len: usize,
    opts: &FlashOptions,
    control: &Control,
    ev: &Sender<Event>,
) -> Result<TargetSuccess> {
    let _ = ev.send(Event::Phase(idx, TargetPhase::Flashing));
    let kind =
        device::target_kind(target).map_err(io_ctx(format!("inspecting {}", target.display())))?;
    let mut out = device::open_for_write(target, kind)
        .map_err(io_ctx(format!("opening {} for writing", target.display())))?;
    let sector = device::sector_size(&out, kind) as usize;
    // Raw devices don't reliably report ENOSPC (macOS returns EINVAL past
    // the end), so check the capacity ourselves.
    let capacity = device::capacity(&out, kind);
    let started = Instant::now();
    let mut written: u64 = 0;

    let (len, checksum) = loop {
        match rx.recv() {
            Ok(Msg::Data(chunk)) => {
                if control.cancelled() {
                    return Err(Error::Cancelled);
                }
                // Raw devices only accept whole sectors: the final chunk is
                // zero-padded by the reader.
                let padded = chunk.len.next_multiple_of(sector).min(chunk.data().len());
                if capacity.is_some_and(|cap| written + padded as u64 > cap) {
                    return Err(Error::TargetTooSmall { written });
                }
                out.write_all(&chunk.data()[..padded])
                    .map_err(|e| map_write_error(e, written, target))?;
                written += chunk.len as u64;
                drop(chunk);
                let _ = ev.send(Event::Bytes(idx, written));
            }
            Ok(Msg::End { len, checksum }) => break (len, checksum),
            // Reader stopped early: cancelled or the source failed.
            Err(_) if control.cancelled() => return Err(Error::Cancelled),
            Err(_) => return Err(Error::SourceInterrupted),
        }
    };
    drop(rx); // release any queued chunk references early
    out.flush().map_err(io_ctx("flushing target"))?;
    device::sync(&out, kind).map_err(io_ctx("syncing target"))?;
    let write_time = started.elapsed();
    debug_assert_eq!(len, written);

    if !opts.verify {
        return Ok(TargetSuccess {
            bytes_written: written,
            verification: Verification::Disabled,
            write_time,
            verify_time: None,
        });
    }

    let _ = ev.send(Event::Phase(idx, TargetPhase::Verifying));
    let started = Instant::now();
    let mut buf = AlignedBuf::new(chunk_len);
    // Devices: verify through the same handle (see `device::open_for_write`).
    // Files: reopen for reading.
    let mut readback = match kind {
        TargetKind::Device => out,
        TargetKind::File => {
            drop(out);
            std::fs::File::open(target).map_err(io_ctx(format!(
                "opening {} for verification",
                target.display()
            )))?
        }
    };
    let verification = match checksum_target(&mut readback, len, sector, &mut buf, control, |n| {
        let _ = ev.send(Event::Bytes(idx, n));
    })? {
        Some(actual) if actual == checksum => Verification::Verified,
        Some(_) => return Err(Error::VerifyMismatch),
        None => Verification::Skipped,
    };
    Ok(TargetSuccess {
        bytes_written: written,
        verification,
        write_time,
        verify_time: Some(started.elapsed()),
    })
}

/// Hash the first `len` bytes of the target. `None` if verification was skipped.
fn checksum_target(
    file: &mut std::fs::File,
    len: u64,
    sector: usize,
    buf: &mut AlignedBuf,
    control: &Control,
    mut on_bytes: impl FnMut(u64),
) -> Result<Option<u64>> {
    file.seek(SeekFrom::Start(0))
        .map_err(io_ctx("seeking to the start of the target"))?;
    let mut hasher = Xxh3::new();
    let mut done: u64 = 0;
    while done < len {
        if control.cancelled() {
            return Err(Error::Cancelled);
        }
        if control.skip_verify.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let remaining = len - done;
        // Keep reads sector-aligned; ignore any padding beyond `len`.
        let want = (remaining.min(buf.len() as u64) as usize)
            .next_multiple_of(sector)
            .min(buf.len());
        let n = read_up_to(file, &mut buf[..want]).map_err(io_ctx("reading back target"))?;
        if n == 0 {
            return Err(Error::VerifyShortRead {
                read: done,
                expected: len,
            });
        }
        let take = (n as u64).min(remaining) as usize;
        hasher.update(&buf[..take]);
        done += take as u64;
        on_bytes(done);
    }
    Ok(Some(hasher.digest()))
}

fn map_write_error(e: io::Error, written: u64, target: &Path) -> Error {
    let out_of_space = matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::WriteZero
    ) || e.raw_os_error() == Some(libc::ENOSPC);
    if out_of_space {
        Error::TargetTooSmall { written }
    } else {
        Error::Io {
            context: format!("writing to {} at offset {written}", target.display()),
            source: e,
        }
    }
}

// ----- single-target convenience API -------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Flashing,
    Verifying,
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub phase: Phase,
    /// Image bytes processed in this phase.
    pub bytes: u64,
    /// Expected total for this phase, if known.
    pub total: Option<u64>,
    /// `true` if `total` is an estimate.
    pub total_estimated: bool,
}

#[derive(Debug, Clone)]
pub struct FlashResult {
    pub bytes_written: u64,
    /// xxh3-64 of the image bytes.
    pub checksum: u64,
    pub verification: Verification,
    pub write_time: Duration,
    pub verify_time: Option<Duration>,
}

/// Write `source` to a single target. Same engine as [`flash_multi`].
pub fn flash(
    source: Source,
    target: &Path,
    opts: &FlashOptions,
    control: &Control,
    mut on_progress: impl FnMut(Progress),
) -> Result<FlashResult> {
    let result = flash_multi(source, &[target.to_path_buf()], opts, control, |p| {
        let t = &p.targets[0];
        let phase = match t.phase {
            TargetPhase::Flashing => Phase::Flashing,
            TargetPhase::Verifying => Phase::Verifying,
            _ => return,
        };
        on_progress(Progress {
            phase,
            bytes: t.bytes,
            total: p.total,
            total_estimated: p.total_estimated,
        });
    })?;
    let target = result.targets.into_iter().next().expect("one target");
    let ok = target.outcome?;
    Ok(FlashResult {
        bytes_written: ok.bytes_written,
        checksum: result.checksum,
        verification: ok.verification,
        write_time: ok.write_time,
        verify_time: ok.verify_time,
    })
}
