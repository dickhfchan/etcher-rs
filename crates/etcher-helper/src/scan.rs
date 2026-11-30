//! `scan`: poll the drive list and emit `drives` whenever it changes
//! (etcher-sdk's scanner emits attach/detach; the GUI only uses the list).

use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::protocol::{Emitter, drive_json};

const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub fn start(emitter: Emitter) {
    thread::Builder::new()
        .name("drive-scanner".into())
        .spawn(move || {
            let mut last: Option<String> = None;
            loop {
                match etcher_drives::list() {
                    Ok(drives) => {
                        let list: Vec<Value> = drives.iter().map(drive_json).collect();
                        let encoded = serde_json::to_string(&list).expect("serialisable");
                        if last.as_deref() != Some(encoded.as_str()) {
                            // Etcher sends the array as a JSON *string*.
                            emitter.emit("drives", Value::String(encoded.clone()));
                            last = Some(encoded);
                        }
                    }
                    Err(e) => emitter.log(format!("drive scan failed: {e}")),
                }
                thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("spawn scanner thread");
}
