//! Do what Etcher's GUI does, from the terminal:
//! spawn the helper, scan for drives, fetch image metadata, flash, print results.
//!
//!   cargo run -p etcher-client --example gui_sim -- [--privileged] <image> <drive>...
//!
//! With `--privileged` you get the OS password prompt (macOS / Linux pkexec),
//! exactly like flashing from the GUI. Uses `target/<profile>/etcher-helper`.

use std::path::PathBuf;
use std::time::Duration;

use etcher_client::{Client, ConnectOptions, SpawnOptions, write_options};
use serde_json::Value;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let privileged = args.iter().any(|a| a == "--privileged");
    args.retain(|a| a != "--privileged");
    if args.len() < 2 {
        eprintln!("usage: gui_sim [--privileged] <image> <drive>...");
        std::process::exit(2);
    }
    let image = args.remove(0);
    let exe = std::env::current_exe()?;
    let helper: PathBuf = exe
        .parent()
        .and_then(|p| p.parent())
        .ok_or("no target dir")?
        .join("etcher-helper");
    let source_type = if image.starts_with("http://") || image.starts_with("https://") {
        "Http"
    } else {
        "File"
    };

    // 1. Unprivileged helper: scan + metadata (Etcher uses port 3434 for this).
    let scan_port = 3434;
    etcher_client::spawn(
        &helper,
        &SpawnOptions {
            port: scan_port,
            ..Default::default()
        },
    )?;
    let mut scanner = Client::connect(
        "127.0.0.1",
        scan_port,
        &ConnectOptions {
            retry_delay: Duration::from_millis(200),
            ..Default::default()
        },
    )?;
    scanner.send("scan", Value::Null)?;
    let drives = scanner
        .wait_for("drives", Duration::from_secs(20))?
        .payload_json();
    let meta = scanner.source_metadata(&image, source_type)?;
    println!(
        "image: {} bytes{}, partitions: {}",
        meta["size"],
        if meta["isSizeEstimated"] == true {
            " (estimated)"
        } else {
            ""
        },
        meta["partitions"].as_array().map_or(0, Vec::len)
    );
    let picked: Vec<Value> = args
        .iter()
        .map(|name| {
            drives
                .as_array()
                .into_iter()
                .flatten()
                .find(|d| d["device"] == format!("/dev/{}", name.trim_start_matches("/dev/")))
                .cloned()
                .ok_or_else(|| format!("{name} not found in drive list"))
        })
        .collect::<Result<_, _>>()?;
    scanner.send("terminate", Value::Null)?;

    // 2. Privileged helper: write (port 3435).
    let write_port = 3435;
    let token = etcher_client::random_token();
    let mut spawned = etcher_client::spawn(
        &helper,
        &SpawnOptions {
            port: write_port,
            privileged,
            token: Some(token.clone()),
            ..Default::default()
        },
    )?;
    let opts = ConnectOptions {
        token: Some(token),
        retry_delay: Duration::from_millis(250),
        ..Default::default()
    };
    println!("waiting for the administrator password dialog...");
    let mut writer = Client::connect_spawned(
        "127.0.0.1",
        write_port,
        &opts,
        &mut spawned,
        Duration::from_secs(300),
    )?;
    writer.send("write", write_options(&image, source_type, &picked))?;
    loop {
        let Some(m) = writer.recv(Duration::from_secs(1))? else {
            continue;
        };
        match m.kind.as_str() {
            "state" => println!(
                "  {:<9} {:>5}%  {:>7.1} MB/s  eta {}s",
                m.payload["type"].as_str().unwrap_or(""),
                m.payload["percentage"]
                    .as_f64()
                    .map_or("?".into(), |p| format!("{p:.0}")),
                m.payload["speed"].as_f64().unwrap_or(0.0) / 1e6,
                m.payload["eta"]
            ),
            "fail" => println!(
                "  FAIL {}: {}",
                m.payload["device"]["device"], m.payload["error"]["message"]
            ),
            "log" => println!("  log: {}", m.payload.as_str().unwrap_or("")),
            "done" => {
                println!(
                    "done: {}",
                    serde_json::to_string_pretty(&m.payload["results"])?
                );
                break;
            }
            _ => {}
        }
    }
    Ok(())
}
