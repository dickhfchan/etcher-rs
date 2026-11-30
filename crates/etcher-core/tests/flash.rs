//! End-to-end: compress an image in every supported format, flash it to
//! files (one or many at once, locally or over HTTP) and check the results.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;

use etcher_core::source::{self, Compression, Location};
use etcher_core::writer::{self, Control, FlashOptions, Phase, TargetPhase, Verification};
use etcher_core::{Error, constraints, partitions};

/// 3 MiB + 123 bytes of pseudo-random data with an MBR at the front,
/// so it's not chunk- or sector-aligned.
fn test_image() -> Vec<u8> {
    let mut x: u64 = 0x9e3779b97f4a7c15;
    let mut img: Vec<u8> = (0..(3 << 20) + 123)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    img[..512].fill(0);
    img[446 + 4] = 0x83;
    img[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    img[446 + 12..446 + 16].copy_from_slice(&4096u32.to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xAA;
    img
}

fn compress(data: &[u8], c: Compression) -> Vec<u8> {
    match c {
        Compression::None => data.to_vec(),
        Compression::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        Compression::Bzip2 => {
            let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        Compression::Xz => {
            let mut e = xz2::write::XzEncoder::new(Vec::new(), 1);
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        Compression::Zstd => zstd::encode_all(data, 1).unwrap(),
        Compression::Zip => {
            let mut buf = std::io::Cursor::new(Vec::new());
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("README.txt", opts).unwrap();
            z.write_all(b"not the image").unwrap();
            z.start_file("os/raspios.img", opts).unwrap();
            z.write_all(data).unwrap();
            z.finish().unwrap();
            buf.into_inner()
        }
    }
}

fn write_compressed(dir: &Path, data: &[u8], c: Compression) -> PathBuf {
    let path = dir.join(format!("image.{}", c.name()));
    fs::write(&path, compress(data, c)).unwrap();
    path
}

fn file(p: &Path) -> Location {
    Location::File(p.to_path_buf())
}

const ALL: [Compression; 6] = [
    Compression::None,
    Compression::Gzip,
    Compression::Bzip2,
    Compression::Xz,
    Compression::Zstd,
    Compression::Zip,
];

#[test]
fn flashes_and_verifies_every_format() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image();
    for c in ALL {
        let img = write_compressed(dir.path(), &data, c);
        let src = source::open(&file(&img)).unwrap();
        assert_eq!(src.info.compression, c, "{c:?} detection");
        match c {
            // bzip2 has no size field; streamed zstd frames omit it.
            Compression::Bzip2 | Compression::Zstd => {
                assert!(src.info.size.is_none_or(|s| s == data.len() as u64))
            }
            _ => assert_eq!(src.info.size, Some(data.len() as u64), "{c:?} size"),
        }
        if c == Compression::Zip {
            assert_eq!(src.info.inner_name.as_deref(), Some("os/raspios.img"));
        }

        let out = dir.path().join(format!("out-{}.img", c.name()));
        let mut phases = vec![];
        let opts = FlashOptions {
            chunk_size: 1 << 20,
            ..Default::default()
        };
        let res = writer::flash(src, &out, &opts, &Control::default(), |p| {
            if phases.last() != Some(&p.phase) {
                phases.push(p.phase);
            }
        })
        .unwrap();

        assert_eq!(res.verification, Verification::Verified);
        assert_eq!(res.bytes_written, data.len() as u64);
        assert_eq!(phases, vec![Phase::Flashing, Phase::Verifying]);
        assert!(fs::read(&out).unwrap() == data, "{c:?} output differs");

        let head = source::read_head(&file(&img), 1 << 20).unwrap();
        let table = partitions::parse(&head).expect("partition table");
        assert_eq!(table.partitions[0].type_id, "0x83");
    }
}

#[test]
fn flashes_several_targets_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image();
    let img = write_compressed(dir.path(), &data, Compression::Xz);
    let targets: Vec<PathBuf> = (0..4)
        .map(|i| dir.path().join(format!("t{i}.img")))
        .collect();
    let mut last = None;
    let res = writer::flash_multi(
        source::open(&file(&img)).unwrap(),
        &targets,
        &FlashOptions {
            chunk_size: 256 << 10,
            ..Default::default()
        },
        &Control::default(),
        |p| last = Some(p.clone()),
    )
    .unwrap();
    assert_eq!(res.succeeded(), 4);
    assert_eq!(res.bytes_read, data.len() as u64);
    for t in &targets {
        assert!(fs::read(t).unwrap() == data);
    }
    let last = last.unwrap();
    assert_eq!(last.total, Some(data.len() as u64));
    assert!(last.targets.iter().all(|t| t.phase == TargetPhase::Done));
}

#[test]
fn one_bad_target_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image();
    let img = write_compressed(dir.path(), &data, Compression::Gzip);
    let good = dir.path().join("good.img");
    let bad = dir.path().join("no-such-dir").join("bad.img");
    // Tiny chunks and only 2 buffers: a leaked buffer would deadlock here.
    let opts = FlashOptions {
        chunk_size: 4096,
        buffers: Some(2),
        ..Default::default()
    };
    let res = writer::flash_multi(
        source::open(&file(&img)).unwrap(),
        &[bad.clone(), good.clone()],
        &opts,
        &Control::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!((res.succeeded(), res.failed()), (1, 1));
    assert!(res.targets[0].outcome.is_err());
    assert!(fs::read(&good).unwrap() == data);
}

/// A FIFO whose reader hangs up after 64 KiB makes a target fail mid-write.
#[cfg(unix)]
#[test]
fn target_failing_mid_write_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image();
    let img = write_compressed(dir.path(), &data, Compression::None);
    let fifo = dir.path().join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let fifo2 = fifo.clone();
    let drain = thread::spawn(move || {
        let mut f = fs::File::open(&fifo2).unwrap();
        let mut buf = vec![0u8; 64 << 10];
        f.read_exact(&mut buf).unwrap();
        // dropping `f` closes the read end -> EPIPE for the writer
    });
    let good = dir.path().join("good.img");
    let opts = FlashOptions {
        chunk_size: 16 << 10,
        buffers: Some(2),
        ..Default::default()
    };
    let res = writer::flash_multi(
        source::open(&file(&img)).unwrap(),
        &[fifo.clone(), good.clone()],
        &opts,
        &Control::default(),
        |_| {},
    )
    .unwrap();
    drain.join().unwrap();
    assert!(res.targets[0].outcome.is_err(), "fifo target should fail");
    assert!(res.targets[1].outcome.is_ok());
    assert!(fs::read(&good).unwrap() == data);
}

#[test]
fn cancel_stops_the_write() {
    let dir = tempfile::tempdir().unwrap();
    let img = write_compressed(dir.path(), &test_image(), Compression::None);
    let control = Control::default();
    control.cancel();
    let err = writer::flash_multi(
        source::open(&file(&img)).unwrap(),
        &[dir.path().join("a.img"), dir.path().join("b.img")],
        &FlashOptions::default(),
        &control,
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
}

#[test]
fn skip_verify_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let img = write_compressed(dir.path(), &test_image(), Compression::None);
    let control = Control::default();
    let res = writer::flash(
        source::open(&file(&img)).unwrap(),
        &dir.path().join("out.img"),
        &FlashOptions {
            chunk_size: 64 << 10,
            ..Default::default()
        },
        &control,
        |p| {
            if p.phase == Phase::Verifying {
                control.skip_verify();
            }
        },
    )
    .unwrap();
    assert_eq!(res.verification, Verification::Skipped);
}

#[test]
fn corrupt_gzip_is_an_error_not_a_silent_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let img = write_compressed(dir.path(), &test_image(), Compression::Gzip);
    let mut bytes = fs::read(&img).unwrap();
    let mid = bytes.len() / 2;
    bytes.truncate(mid);
    fs::write(&img, bytes).unwrap();
    let src = source::open(&file(&img)).unwrap();
    let out = dir.path().join("out.img");
    assert!(
        writer::flash(
            src,
            &out,
            &FlashOptions::default(),
            &Control::default(),
            |_| {}
        )
        .is_err()
    );
}

#[test]
fn requirements_from_source_info() {
    let dir = tempfile::tempdir().unwrap();
    let img = write_compressed(dir.path(), &test_image(), Compression::Gzip);
    let src = source::open(&file(&img)).unwrap();
    let req = constraints::ImageRequirements::from(&src.info);
    assert!(req.size_estimated);
    assert_eq!(req.compressed_size, Some(fs::metadata(&img).unwrap().len()));
}

// ----- HTTP ----------------------------------------------------------------

/// Minimal HTTP/1.1 server: `/image` returns `body`, anything else 404.
/// `chunked` omits Content-Length (like many CDNs streaming compressed data).
fn serve(body: Vec<u8>, chunked: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if !request_line.starts_with("GET /image ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                if chunked {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                    for part in body.chunks(100_000) {
                        let _ = write!(stream, "{:x}\r\n", part.len());
                        let _ = stream.write_all(part);
                        let _ = stream.write_all(b"\r\n");
                    }
                    let _ = stream.write_all(b"0\r\n\r\n");
                } else {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                }
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn flashes_from_http_in_every_format() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image();
    for c in ALL {
        for chunked in [false, true] {
            let base = serve(compress(&data, c), chunked);
            let loc = Location::parse(&format!("{base}/image"));
            let src = source::open(&loc).unwrap();
            assert_eq!(src.info.compression, c);
            if c == Compression::None && !chunked {
                assert_eq!(src.info.size, Some(data.len() as u64));
            }
            if c == Compression::Zip {
                assert_eq!(src.info.inner_name.as_deref(), Some("os/raspios.img"));
            }
            let out = dir.path().join(format!("http-{}-{chunked}.img", c.name()));
            let res = writer::flash(
                src,
                &out,
                &FlashOptions::default(),
                &Control::default(),
                |_| {},
            )
            .unwrap();
            assert_eq!(res.verification, Verification::Verified);
            assert!(fs::read(&out).unwrap() == data, "{c:?} chunked={chunked}");
        }
    }
}

#[test]
fn http_errors_are_reported() {
    let base = serve(vec![], false);
    let err = source::open(&Location::parse(&format!("{base}/missing.img")))
        .err()
        .unwrap();
    assert!(
        matches!(err, Error::Http(ref m) if m.contains("404")),
        "{err}"
    );
}
