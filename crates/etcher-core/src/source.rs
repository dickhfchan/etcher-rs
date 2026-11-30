//! Image sources: open a local file or an HTTP(S) URL, detect compression
//! from magic bytes and produce a stream of the *decompressed* image bytes.

use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;
use std::time::Duration;

use crate::device::{self, TargetKind};
use crate::error::{Error, Result, io_ctx};

/// Extensions Etcher accepts (from `lib/shared/supported-formats.ts`).
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "bin",
    "bz2",
    "dmg",
    "dsk",
    "etch",
    "gz",
    "hddimg",
    "img",
    "iso",
    "raw",
    "rpi-sdimg",
    "sdcard",
    "vhd",
    "wic",
    "xz",
    "zip",
    "zst",
];

/// Extensions that identify the disk image inside a zip archive.
const IMAGE_EXTENSIONS_IN_ZIP: &[&str] = &[
    "bin",
    "dsk",
    "etch",
    "hddimg",
    "img",
    "iso",
    "raw",
    "rpi-sdimg",
    "sdcard",
    "wic",
];

const BUF_SIZE: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
    Zip,
}

impl Compression {
    pub fn name(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Gzip => "gzip",
            Compression::Bzip2 => "bzip2",
            Compression::Xz => "xz",
            Compression::Zstd => "zstd",
            Compression::Zip => "zip",
        }
    }

    /// Detect compression from the first bytes of a file.
    pub fn detect(magic: &[u8]) -> Compression {
        match magic {
            [0x1f, 0x8b, ..] => Compression::Gzip,
            [b'B', b'Z', b'h', ..] => Compression::Bzip2,
            [0xfd, b'7', b'z', b'X', b'Z', 0x00, ..] => Compression::Xz,
            [0x28, 0xb5, 0x2f, 0xfd, ..] => Compression::Zstd,
            [b'P', b'K', 0x03, 0x04, ..] => Compression::Zip,
            _ => Compression::None,
        }
    }
}

/// Where an image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    File(PathBuf),
    Url(String),
}

impl Location {
    /// `http://` and `https://` strings are URLs; anything else is a path.
    pub fn parse(s: &str) -> Location {
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            Location::Url(s.to_string())
        } else {
            Location::File(PathBuf::from(s))
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Location::File(p) => Some(p),
            Location::Url(_) => None,
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::File(p) => write!(f, "{}", p.display()),
            Location::Url(u) => f.write_str(&redact_url(u)),
        }
    }
}

/// Hide `user:password@` in URLs before showing them.
fn redact_url(url: &str) -> String {
    match (url.find("://"), url.find('@')) {
        (Some(scheme_end), Some(at))
            if at > scheme_end && !url[scheme_end + 3..at].contains('/') =>
        {
            format!("{}***@{}", &url[..scheme_end + 3], &url[at + 1..])
        }
        _ => url.to_string(),
    }
}

/// What we know about an image before writing it.
#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub location: Location,
    pub compression: Compression,
    /// Size of the file on disk / Content-Length, if known.
    pub compressed_size: Option<u64>,
    /// Size of the decompressed image, if known.
    pub size: Option<u64>,
    /// `true` when `size` is a guess or unknown (the writer learns the real
    /// size as it goes).
    pub size_estimated: bool,
    /// Name of the image entry inside a zip archive.
    pub inner_name: Option<String>,
}

/// An opened image: metadata plus a reader yielding decompressed bytes.
pub struct Source {
    pub info: SourceInfo,
    pub reader: Box<dyn Read + Send>,
    /// Raw (still compressed) bytes consumed from the file / download so far;
    /// compare with `info.compressed_size` for progress when the
    /// decompressed size isn't known.
    pub raw_read: Arc<AtomicU64>,
}

/// Counts bytes passing through a reader.
struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: Seek> Seek for CountingReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Open a file path or URL.
pub fn open(location: &Location) -> Result<Source> {
    let mut src = match location {
        Location::File(p) => open_file(p)?,
        Location::Url(u) => open_url(u)?,
    };
    if src.info.size.is_none() {
        src.info.size_estimated = true;
    }
    Ok(src)
}

/// Open a local image file. Seekable, so sizes can be read from trailers.
pub fn open_file(path: &Path) -> Result<Source> {
    let mut file = File::open(path).map_err(io_ctx(format!("opening {}", path.display())))?;
    let meta = file.metadata().map_err(io_ctx("reading image metadata"))?;
    if meta.is_dir() {
        return Err(Error::InvalidSource(format!(
            "{} is a directory",
            path.display()
        )));
    }
    let raw_read = Arc::new(AtomicU64::new(0));

    // A drive as the source (cloning a card): raw, uncompressed, and sized
    // by ioctl because metadata().len() is 0 for devices. No magic sniffing:
    // raw nodes reject reads that aren't whole sectors.
    if device::target_kind(path).map_err(io_ctx("inspecting source"))? == TargetKind::Device {
        let size = device::capacity(&file, TargetKind::Device);
        let info = SourceInfo {
            location: Location::File(path.to_path_buf()),
            compression: Compression::None,
            compressed_size: size,
            size,
            size_estimated: false,
            inner_name: None,
        };
        let reader = Box::new(CountingReader {
            inner: file,
            count: raw_read.clone(),
        });
        return Ok(Source {
            info,
            reader,
            raw_read,
        });
    }
    let compressed_size = meta.len();

    let mut magic = [0u8; 8];
    let n = read_up_to(&mut file, &mut magic).map_err(io_ctx("reading image header"))?;
    let compression = Compression::detect(&magic[..n]);

    let mut info = SourceInfo {
        location: Location::File(path.to_path_buf()),
        compression,
        compressed_size: Some(compressed_size),
        size: None,
        size_estimated: false,
        inner_name: None,
    };

    match compression {
        Compression::None => info.size = Some(compressed_size),
        Compression::Gzip => {
            // ISIZE trailer: uncompressed size mod 2^32 of the last member.
            info.size = read_gzip_isize(&mut file);
            info.size_estimated = true;
        }
        Compression::Xz => info.size = read_xz_uncompressed_size(&mut file),
        Compression::Zstd => {
            file.seek(SeekFrom::Start(0))
                .map_err(io_ctx("seeking image"))?;
            let mut head = [0u8; 18];
            let n = read_up_to(&mut file, &mut head).map_err(io_ctx("reading image header"))?;
            if let Ok(Some(size)) = zstd::zstd_safe::get_frame_content_size(&head[..n]) {
                info.size = Some(size);
                info.size_estimated = true; // only the first frame
            }
        }
        Compression::Zip => {
            file.seek(SeekFrom::Start(0))
                .map_err(io_ctx("seeking image"))?;
            let counted = CountingReader {
                inner: file,
                count: raw_read.clone(),
            };
            let (reader, name, size) = open_zip_archive(counted)?;
            raw_read.store(0, Ordering::Relaxed); // don't count the central directory scan
            info.inner_name = Some(name);
            info.size = Some(size);
            return Ok(Source {
                info,
                reader,
                raw_read,
            });
        }
        Compression::Bzip2 => {}
    }
    file.seek(SeekFrom::Start(0))
        .map_err(io_ctx("seeking image"))?;
    let counted = CountingReader {
        inner: file,
        count: raw_read.clone(),
    };
    let reader = stream_decoder(
        compression,
        Box::new(BufReader::with_capacity(BUF_SIZE, counted)),
    )?;
    Ok(Source {
        info,
        reader,
        raw_read,
    })
}

/// Extra request settings for HTTP sources (Etcher lets the image URL carry
/// basic-auth credentials and arbitrary headers).
#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    pub basic_auth: Option<(String, Option<String>)>,
    pub headers: Vec<(String, String)>,
}

/// Open an image over HTTP(S). The body is streamed and never seeked, like
/// Etcher's `avoidRandomAccess` mode; zips are read entry by entry.
pub fn open_url(url: &str) -> Result<Source> {
    open_url_with(url, &HttpOptions::default())
}

/// [`open_url`] with authentication / custom headers.
pub fn open_url_with(url: &str, http: &HttpOptions) -> Result<Source> {
    let mut src = open_url_inner(url, http)?;
    if src.info.size.is_none() {
        src.info.size_estimated = true;
    }
    Ok(src)
}

fn open_url_inner(url: &str, http: &HttpOptions) -> Result<Source> {
    let client = reqwest::blocking::Client::builder()
        .timeout(None::<Duration>) // images can take hours to download
        .connect_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30)) // detect dead connections mid-download
        .user_agent(concat!("etcher-rs/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Http(format!("creating HTTP client: {e}")))?;
    let mut request = client.get(url);
    if let Some((user, pass)) = &http.basic_auth {
        request = request.basic_auth(user, pass.as_ref());
    }
    for (k, v) in &http.headers {
        request = request.header(k.as_str(), v.as_str());
    }
    let response = request
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| Error::Http(e.without_url().to_string()))?;
    let content_length = response.content_length();
    let final_url = response.url().as_str().to_string();

    let raw_read = Arc::new(AtomicU64::new(0));
    let counted = CountingReader {
        inner: response,
        count: raw_read.clone(),
    };
    let mut body = BufReader::with_capacity(BUF_SIZE, counted);
    let magic = body.fill_buf().map_err(io_ctx("reading response"))?;
    let compression = Compression::detect(magic);

    let mut info = SourceInfo {
        location: Location::Url(url.to_string()),
        compression,
        compressed_size: content_length,
        size: (compression == Compression::None)
            .then_some(content_length)
            .flatten(),
        size_estimated: false,
        inner_name: None,
    };

    let reader: Box<dyn Read + Send> = Box::new(body);
    if compression == Compression::Zip {
        let (reader, name, size) = open_zip_stream(reader, &final_url)?;
        info.inner_name = Some(name);
        info.size = size;
        return Ok(Source {
            info,
            reader,
            raw_read,
        });
    }
    Ok(Source {
        info,
        reader: stream_decoder(compression, reader)?,
        raw_read,
    })
}

/// Wrap a raw byte stream in the decoder for `compression` (not zip).
fn stream_decoder(
    compression: Compression,
    r: Box<dyn Read + Send>,
) -> Result<Box<dyn Read + Send>> {
    Ok(match compression {
        Compression::None => r,
        Compression::Gzip => Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(
            BUF_SIZE, r,
        ))),
        Compression::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(BufReader::with_capacity(
            BUF_SIZE, r,
        ))),
        Compression::Xz => Box::new(xz2::read::XzDecoder::new_multi_decoder(
            BufReader::with_capacity(BUF_SIZE, r),
        )),
        Compression::Zstd => Box::new(
            zstd::stream::read::Decoder::new(r).map_err(io_ctx("initialising zstd decoder"))?,
        ),
        Compression::Zip => unreachable!("zip is handled by open_zip_*"),
    })
}

/// Read the first `n` decompressed bytes of an image (for partition-table inspection).
pub fn read_head(location: &Location, n: usize) -> Result<Vec<u8>> {
    read_head_of(&mut open(location)?, n)
}

/// Read the first `n` decompressed bytes of an already-open source
/// (consumes them; open the image again to flash it).
pub fn read_head_of(src: &mut Source, n: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let got = read_up_to(&mut src.reader, &mut buf).map_err(io_ctx("decompressing image"))?;
    buf.truncate(got);
    Ok(buf)
}

/// Fill `buf` as far as possible; returns bytes read (< len only at EOF).
pub fn read_up_to<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn read_gzip_isize(file: &mut File) -> Option<u64> {
    let len = file.metadata().ok()?.len();
    if len < 18 {
        return None;
    }
    file.seek(SeekFrom::End(-4)).ok()?;
    let mut b = [0u8; 4];
    file.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b) as u64)
}

/// Sum the uncompressed sizes recorded in the xz index (last stream only).
/// Returns `None` if the file doesn't look like a well-formed single stream.
fn read_xz_uncompressed_size(file: &mut File) -> Option<u64> {
    let len = file.metadata().ok()?.len();
    if len < 32 {
        return None;
    }
    // Stream footer: CRC32(4) | Backward Size(4) | Stream Flags(2) | "YZ"(2)
    file.seek(SeekFrom::End(-12)).ok()?;
    let mut footer = [0u8; 12];
    file.read_exact(&mut footer).ok()?;
    if &footer[10..12] != b"YZ" {
        return None; // stream padding or multiple streams; give up
    }
    let backward = u32::from_le_bytes(footer[4..8].try_into().ok()?) as u64;
    let index_size = (backward + 1) * 4;
    if index_size + 12 > len || index_size > 64 << 20 {
        return None;
    }
    file.seek(SeekFrom::End(-12 - index_size as i64)).ok()?;
    let mut index = vec![0u8; index_size as usize];
    file.read_exact(&mut index).ok()?;
    if index[0] != 0x00 {
        return None;
    }
    let mut pos = 1;
    let records = read_varint(&index, &mut pos)?;
    let mut total: u64 = 0;
    for _ in 0..records {
        let _unpadded = read_varint(&index, &mut pos)?;
        total = total.checked_add(read_varint(&index, &mut pos)?)?;
    }
    Some(total)
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value: u64 = 0;
    for i in 0..9 {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        value |= ((byte & 0x7f) as u64) << (i * 7);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn has_image_extension(name: &str) -> bool {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    IMAGE_EXTENSIONS_IN_ZIP.contains(&ext.as_str())
}

/// Pick the image entry in a seekable zip (central directory available) and
/// stream it from a background thread (a `ZipFile` borrows its archive, so
/// it can't be returned directly).
fn open_zip_archive<R: Read + Seek + Send + 'static>(
    file: R,
) -> Result<(Box<dyn Read + Send>, String, u64)> {
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| Error::InvalidSource(format!("invalid zip archive: {e}")))?;

    let mut best: Option<(usize, String, u64, bool)> = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| Error::InvalidSource(format!("reading zip entry: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| Error::InvalidSource(format!("invalid zip entry name: {e}")))?
            .into_owned();
        let is_image = has_image_extension(&name);
        let size = entry.size();
        // Prefer image extensions, then the largest entry.
        let better = match &best {
            None => true,
            Some((_, _, bsize, bimg)) => (is_image, size) > (*bimg, *bsize),
        };
        if better {
            best = Some((i, name, size, is_image));
        }
    }
    let (index, name, size, _) =
        best.ok_or_else(|| Error::InvalidSource("zip archive contains no files".into()))?;

    let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(4);
    spawn_named("zip-reader", move || match archive.by_index(index) {
        Ok(mut entry) => pump(&mut entry, &tx),
        Err(e) => {
            let _ = tx.send(Err(io::Error::other(e)));
        }
    })?;
    Ok((Box::new(ChannelReader::new(rx)), name, size))
}

/// Stream a zip without seeking: walk local file headers until the first
/// entry with an image extension. Without a central directory we can't pick
/// "the largest", and the size may be missing (data-descriptor zips).
fn open_zip_stream(
    mut stream: Box<dyn Read + Send>,
    what: &str,
) -> Result<(Box<dyn Read + Send>, String, Option<u64>)> {
    let (meta_tx, meta_rx) = sync_channel::<std::result::Result<(String, Option<u64>), String>>(1);
    let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(4);
    spawn_named("zip-stream-reader", move || {
        loop {
            match zip::read::read_zipfile_from_stream(&mut stream) {
                Ok(Some(mut entry)) => {
                    let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
                    if entry.is_dir() || !has_image_extension(&name) {
                        continue; // dropping `entry` skips over its data
                    }
                    let size = Some(entry.size()).filter(|s| *s > 0);
                    if meta_tx.send(Ok((name, size))).is_err() {
                        return;
                    }
                    pump(&mut entry, &tx);
                    return;
                }
                Ok(None) => {
                    let _ = meta_tx.send(Err(
                        "zip archive contains no disk image (.img, .iso, ...)".into(),
                    ));
                    return;
                }
                Err(e) => {
                    let _ = meta_tx.send(Err(format!("invalid zip archive: {e}")));
                    return;
                }
            }
        }
    })?;
    let (name, size) = meta_rx
        .recv()
        .map_err(|_| Error::InvalidSource(format!("{what}: zip reader stopped unexpectedly")))?
        .map_err(Error::InvalidSource)?;
    Ok((Box::new(ChannelReader::new(rx)), name, size))
}

fn spawn_named(name: &str, f: impl FnOnce() + Send + 'static) -> Result<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map(|_| ())
        .map_err(io_ctx("spawning reader thread"))
}

/// Copy `r` into the channel in 1 MiB chunks, forwarding errors.
fn pump(r: &mut impl Read, tx: &SyncSender<io::Result<Vec<u8>>>) {
    loop {
        let mut chunk = vec![0u8; BUF_SIZE];
        match read_up_to(r, &mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                chunk.truncate(n);
                if tx.send(Ok(chunk)).is_err() {
                    return; // consumer went away
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        }
    }
}

/// `Read` adapter over a channel of chunks; propagates producer errors.
struct ChannelReader {
    rx: Receiver<io::Result<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: Receiver<io::Result<Vec<u8>>>) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(Ok(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(0), // producer finished
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_parse() {
        assert_eq!(
            Location::parse("HTTPS://x/y.img"),
            Location::Url("HTTPS://x/y.img".into())
        );
        assert_eq!(
            Location::parse("./http.img"),
            Location::File("./http.img".into())
        );
    }

    #[test]
    fn redacts_credentials() {
        assert_eq!(
            redact_url("https://u:p@host/a.img"),
            "https://***@host/a.img"
        );
        assert_eq!(redact_url("https://host/a@b.img"), "https://host/a@b.img");
    }
}
