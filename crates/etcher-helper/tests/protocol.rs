//! Drive the real `etcher-helper` binary over WebSocket exactly like
//! Etcher's GUI does (`lib/gui/app/modules/api.ts`, `image-writer.ts`).

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use etcher_client::{Client, ConnectOptions, Message, SpawnOptions, write_options};
use serde_json::{Value, json};

const HELPER: &str = env!("CARGO_BIN_EXE_etcher-helper");

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Helper {
    child: Child,
    port: u16,
}

impl Helper {
    fn start(timeout_ms: u64, token: Option<&str>) -> Helper {
        let port = free_port();
        let opts = SpawnOptions {
            port,
            terminate_timeout_ms: timeout_ms,
            token: token.map(str::to_string),
            ..Default::default()
        };
        let mut spawned = etcher_client::spawn(Path::new(HELPER), &opts).unwrap();
        Helper {
            child: spawned.child.take().unwrap(),
            port,
        }
    }

    fn connect(&self) -> Client {
        self.connect_with(&ConnectOptions::default()).unwrap()
    }

    fn connect_with(&self, opts: &ConnectOptions) -> etcher_client::Result<Client> {
        let opts = ConnectOptions {
            attempts: opts.attempts.max(1),
            retry_delay: Duration::from_millis(100),
            ..opts.clone()
        };
        Client::connect("127.0.0.1", self.port, &opts)
    }

    fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "helper didn't exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn test_image(size: usize) -> Vec<u8> {
    let mut x: u64 = 0x2545F4914F6CDD1D;
    let mut img: Vec<u8> = (0..size)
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

fn write_xz(dir: &Path, data: &[u8]) -> PathBuf {
    let path = dir.join("image.img.xz");
    let mut e = xz2::write::XzEncoder::new(Vec::new(), 1);
    e.write_all(data).unwrap();
    fs::write(&path, e.finish().unwrap()).unwrap();
    path
}

/// A file destination in the shape the GUI sends (a drivelist drive).
fn dest(path: &Path) -> Value {
    json!({ "device": path.to_str().unwrap(), "raw": path.to_str().unwrap(), "description": "test file", "size": 1u64 << 30 })
}

/// Collect messages until `done` (or the connection closes).
fn collect(client: &mut Client, timeout: Duration) -> Vec<Message> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match client.recv(Duration::from_millis(200)) {
            Ok(Some(m)) => {
                let done = m.kind == "done";
                out.push(m);
                if done {
                    break;
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    out
}

fn of_kind<'a>(msgs: &'a [Message], kind: &str) -> Vec<&'a Message> {
    msgs.iter().filter(|m| m.kind == kind).collect()
}

#[test]
fn source_metadata_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image(1 << 20);
    let img = write_xz(dir.path(), &data);
    let helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    let meta = c.source_metadata(img.to_str().unwrap(), "File").unwrap();
    assert_eq!(meta["size"], json!(data.len()));
    assert_eq!(meta["isSizeEstimated"], json!(false));
    assert_eq!(meta["hasMBR"], json!(true));
    assert_eq!(meta["partitions"][0]["type"], json!(0x83));
    assert_eq!(meta["partitions"][0]["offset"], json!(2048 * 512));
    assert_eq!(meta["extension"], json!("xz"));
    assert_eq!(meta["path"], json!(img.to_str().unwrap()));

    // Errors give {} (Etcher behaviour) rather than hanging the GUI.
    let missing = c.source_metadata("/no/such/image.img", "File").unwrap();
    assert_eq!(missing, json!({}));
}

#[test]
fn writes_two_destinations_and_reports_like_etcher() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image((8 << 20) + 77);
    let img = write_xz(dir.path(), &data);
    let (a, b) = (dir.path().join("a.img"), dir.path().join("b.img"));
    let mut helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[dest(&a), dest(&b)]),
    )
    .unwrap();
    let msgs = collect(&mut c, Duration::from_secs(60));

    let states = of_kind(&msgs, "state");
    assert!(states.iter().any(|m| m.payload["type"] == "flashing"));
    assert!(states.iter().any(|m| m.payload["type"] == "verifying"));
    let last = &states.last().unwrap().payload;
    for key in [
        "active",
        "failed",
        "type",
        "percentage",
        "speed",
        "position",
        "size",
        "startTime",
    ] {
        assert!(last.get(key).is_some(), "state missing {key}: {last}");
    }

    let done = of_kind(&msgs, "done");
    assert_eq!(done.len(), 1, "{msgs:?}");
    let results = &done[0].payload["results"];
    assert_eq!(results["devices"], json!({ "failed": 0, "successful": 2 }));
    assert_eq!(results["errors"], json!([]));
    assert_eq!(results["bytesWritten"], json!(data.len()));
    assert!(
        of_kind(&msgs, "log").iter().any(|m| m
            .payload
            .as_str()
            .unwrap_or("")
            .starts_with("Image: "))
    );

    assert!(fs::read(&a).unwrap() == data);
    assert!(fs::read(&b).unwrap() == data);
    assert_eq!(helper.wait(Duration::from_secs(5)).code(), Some(0));
}

#[test]
fn refuses_devices_that_are_not_listed_drives() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image(1 << 20);
    let img = write_xz(dir.path(), &data);
    let good = dir.path().join("good.img");
    // A client claiming /dev/null (or any device not in our drive list) gets
    // nothing written, even if it sends a convincing drive object.
    let evil =
        json!({ "device": "/dev/null", "raw": "/dev/null", "description": "totally a USB stick" });
    let mut helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[evil, dest(&good)]),
    )
    .unwrap();
    let msgs = collect(&mut c, Duration::from_secs(30));

    let fails = of_kind(&msgs, "fail");
    assert_eq!(fails.len(), 1);
    assert_eq!(fails[0].payload["device"]["device"], json!("/dev/null"));
    let results = &of_kind(&msgs, "done")[0].payload["results"];
    assert_eq!(results["devices"], json!({ "failed": 1, "successful": 1 }));
    assert_eq!(results["errors"][0]["device"], json!("/dev/null"));
    assert!(fs::read(&good).unwrap() == data);
    assert_eq!(helper.wait(Duration::from_secs(5)).code(), Some(1));
}

#[test]
fn cancel_aborts_without_done() {
    let dir = tempfile::tempdir().unwrap();
    // 4 GB of zeros, zstd-compressed to a few hundred KB: long enough to cancel mid-way.
    let img = dir.path().join("zeros.img.zst");
    {
        let mut enc = zstd::Encoder::new(fs::File::create(&img).unwrap(), 1).unwrap();
        let block = vec![0u8; 1 << 20];
        for _ in 0..4096 {
            enc.write_all(&block).unwrap();
        }
        enc.finish().unwrap();
    }
    let out = dir.path().join("out.img");
    let mut helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[dest(&out)]),
    )
    .unwrap();
    c.wait_for("state", Duration::from_secs(30)).unwrap();
    c.send("cancel", json!("cancel")).unwrap();
    let msgs = collect(&mut c, Duration::from_secs(30));
    assert!(!of_kind(&msgs, "abort").is_empty(), "{msgs:?}");
    assert!(of_kind(&msgs, "done").is_empty());
    assert_eq!(helper.wait(Duration::from_secs(10)).code(), Some(1));
    assert!(fs::metadata(&out).unwrap().len() < 4 << 30);
}

#[test]
fn skip_during_verification_finishes_the_write() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image(32 << 20);
    let img = write_xz(dir.path(), &data);
    let out = dir.path().join("out.img");
    let mut helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[dest(&out)]),
    )
    .unwrap();
    loop {
        let m = c.wait_for("state", Duration::from_secs(30)).unwrap();
        if m.payload["type"] == "verifying" {
            break;
        }
    }
    c.send("skip", json!("skip")).unwrap();
    let msgs = collect(&mut c, Duration::from_secs(30));
    assert!(!of_kind(&msgs, "skip").is_empty());
    assert!(of_kind(&msgs, "done").is_empty());
    assert_eq!(helper.wait(Duration::from_secs(10)).code(), Some(1));
    assert!(
        fs::read(&out).unwrap() == data,
        "skip must not cut the write short"
    );
}

#[test]
fn scan_reports_drives() {
    let helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send("scan", json!({})).unwrap();
    let drives = c.wait_for("drives", Duration::from_secs(20)).unwrap();
    assert!(
        drives.payload.is_string(),
        "drives payload is a JSON string in Etcher"
    );
    let list = drives.payload_json();
    let list = list.as_array().unwrap();
    for d in list {
        for key in [
            "device",
            "raw",
            "description",
            "size",
            "isSystem",
            "isRemovable",
            "mountpoints",
            "displayName",
        ] {
            assert!(d.get(key).is_some(), "drive missing {key}: {d}");
        }
    }
}

#[test]
fn exits_when_heartbeats_stop() {
    let mut helper = Helper::start(1_500, None);
    let mut c = helper.connect();
    c.send("heartbeat", json!({})).unwrap(); // re-arms the timer (cleared by `ready`)
    c.stop_heartbeats();
    let t = Instant::now();
    assert_eq!(helper.wait(Duration::from_secs(10)).code(), Some(0));
    assert!(t.elapsed() >= Duration::from_millis(1_000));
}

#[test]
fn exits_when_nobody_connects() {
    let mut helper = Helper::start(800, None);
    assert_eq!(helper.wait(Duration::from_secs(10)).code(), Some(0));
}

#[test]
fn rejects_web_pages_and_second_clients() {
    let helper = Helper::start(10_000, None);
    let evil = ConnectOptions {
        origin: Some("https://evil.example".into()),
        attempts: 20,
        ..Default::default()
    };
    assert!(
        helper.connect_with(&evil).is_err(),
        "browser origin must be rejected"
    );
    // A rejected handshake doesn't use up the single client slot.
    let app = ConnectOptions {
        origin: Some("file://".into()),
        ..Default::default()
    };
    let _first = helper.connect_with(&app).unwrap();
    let second = ConnectOptions {
        attempts: 1,
        ..Default::default()
    };
    assert!(
        helper.connect_with(&second).is_err(),
        "only one client allowed"
    );
}

#[test]
fn token_is_required_when_configured() {
    let helper = Helper::start(10_000, Some("s3cret"));
    let wrong = ConnectOptions {
        token: Some("nope".into()),
        attempts: 20,
        ..Default::default()
    };
    assert!(helper.connect_with(&wrong).is_err());
    let right = ConnectOptions {
        token: Some("s3cret".into()),
        ..Default::default()
    };
    assert!(helper.connect_with(&right).is_ok());
}

#[test]
fn final_state_stays_on_the_last_phase() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image(4 << 20);
    let img = write_xz(dir.path(), &data);
    let out = dir.path().join("out.img");
    let helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[dest(&out)]),
    )
    .unwrap();
    let msgs = collect(&mut c, Duration::from_secs(30));
    let states = of_kind(&msgs, "state");
    let types: Vec<&str> = states
        .iter()
        .map(|m| m.payload["type"].as_str().unwrap())
        .collect();
    let first_verify = types
        .iter()
        .position(|t| *t == "verifying")
        .expect("a verifying state");
    assert!(
        types[first_verify..].iter().all(|t| *t == "verifying"),
        "{types:?}"
    );
    let last = &states.last().unwrap().payload;
    assert_eq!(last["percentage"], json!(100.0));
    assert_eq!(
        of_kind(&msgs, "done")[0].payload["results"]["sourceMetadata"]["name"],
        json!("image.img.xz")
    );
}

#[test]
fn failed_flash_does_not_report_100_percent() {
    let dir = tempfile::tempdir().unwrap();
    let data = test_image(4 << 20);
    let img = write_xz(dir.path(), &data);
    // The only destination can't be written (its directory doesn't exist).
    let bad = dir.path().join("missing-dir").join("out.img");
    let mut helper = Helper::start(10_000, None);
    let mut c = helper.connect();
    c.send(
        "write",
        write_options(img.to_str().unwrap(), "File", &[dest(&bad)]),
    )
    .unwrap();
    let msgs = collect(&mut c, Duration::from_secs(30));
    assert_eq!(
        of_kind(&msgs, "done")[0].payload["results"]["devices"]["failed"],
        json!(1)
    );
    for m in of_kind(&msgs, "state") {
        assert_ne!(m.payload["percentage"], json!(100.0), "{}", m.payload);
    }
    assert_eq!(helper.wait(Duration::from_secs(5)).code(), Some(1));
}
