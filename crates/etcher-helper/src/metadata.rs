//! `sourceMetadata`: describe an image before flashing (size, partitions...).
//! Mirrors `lib/util/source-metadata.ts`.

use std::path::Path;

use etcher_core::partitions::{self, TableKind};
use etcher_core::source::{self, HttpOptions, Source};
use serde_json::{Value, json};

use crate::protocol::{Emitter, percent_decode};

/// Where to read an image from, as Etcher describes it.
pub enum ImageLocation {
    File(String),
    Http { url: String, options: HttpOptions },
}

/// Etcher's rules: a (URL-encoded) JSON axios config is HTTP; otherwise
/// `SourceType` decides between a file path and a URL.
pub fn parse_location(selected: &str, source_type: &str, auth: Option<&Value>) -> ImageLocation {
    let mut options = HttpOptions::default();
    if let Some(auth) = auth
        && let Some(user) = auth.get("username").and_then(Value::as_str)
    {
        let pass = auth
            .get("password")
            .and_then(Value::as_str)
            .map(str::to_string);
        options.basic_auth = Some((user.to_string(), pass));
    }
    let decoded = percent_decode(selected);
    if let Ok(Value::Object(config)) = serde_json::from_str::<Value>(&decoded)
        && let Some(url) = config.get("url").and_then(Value::as_str)
    {
        if let Some(Value::Object(headers)) = config.get("headers") {
            for (k, v) in headers {
                if let Some(v) = v.as_str() {
                    options.headers.push((k.clone(), v.to_string()));
                }
            }
        }
        if let Some(a) = config.get("auth")
            && let Some(user) = a.get("username").and_then(Value::as_str)
        {
            let pass = a
                .get("password")
                .and_then(Value::as_str)
                .map(str::to_string);
            options.basic_auth = Some((user.to_string(), pass));
        }
        return ImageLocation::Http {
            url: url.to_string(),
            options,
        };
    }
    if source_type == "File" {
        ImageLocation::File(selected.to_string())
    } else {
        ImageLocation::Http {
            url: selected.to_string(),
            options,
        }
    }
}

pub fn open(location: &ImageLocation) -> etcher_core::Result<Source> {
    match location {
        ImageLocation::File(p) => source::open_file(Path::new(p)),
        ImageLocation::Http { url, options } => source::open_url_with(url, options),
    }
}

/// Handle a `sourceMetadata` request (payload is a JSON *string*).
/// Like Etcher, failures produce `{}` so the GUI doesn't hang.
pub fn handle(params: &Value, emitter: &Emitter) -> Value {
    let parsed: Value = match params {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Some(selected) = parsed.get("selected").and_then(Value::as_str) else {
        return json!({}); // a drive as source: Etcher returns {} too
    };
    let source_type = parsed
        .get("SourceType")
        .and_then(Value::as_str)
        .unwrap_or("File");
    let location = parse_location(selected, source_type, parsed.get("auth"));
    match describe(&location, selected) {
        Ok(v) => v,
        Err(e) => {
            emitter.log(format!("sourceMetadata failed: {}", e.chain()));
            json!({})
        }
    }
}

fn describe(location: &ImageLocation, selected: &str) -> etcher_core::Result<Value> {
    let mut src = open(location)?;
    let info = src.info.clone();
    let head = source::read_head_of(&mut src, 1 << 20)?;
    drop(src);

    let table = partitions::parse(&head);
    let parts: Vec<Value> = table
        .iter()
        .flat_map(|t| t.partitions.iter().map(move |p| (t.kind, p)))
        .map(|(kind, p)| match kind {
            TableKind::Mbr => json!({
                "offset": p.offset, "size": p.size, "index": p.index, "extended": false,
                "type": u8::from_str_radix(p.type_id.trim_start_matches("0x"), 16).unwrap_or(0),
            }),
            TableKind::Gpt => json!({
                "offset": p.offset, "size": p.size, "index": p.index, "extended": false,
                "type": p.type_id.to_lowercase(), "name": p.name,
                "firstLBA": p.offset / 512, "lastLBA": (p.offset + p.size) / 512 - 1,
            }),
        })
        .collect();

    let base = Path::new(selected.split(['?', '#']).next().unwrap_or(selected));
    let name = info
        .inner_name
        .clone()
        .or_else(|| base.file_name().map(|n| n.to_string_lossy().into_owned()));
    let extension = base.extension().map(|e| e.to_string_lossy().into_owned());

    let mut v = json!({
        "size": info.size,
        "compressedSize": info.compressed_size,
        "isSizeEstimated": info.size_estimated,
        "name": name,
        "hasMBR": table.is_some(),
        "partitions": parts,
        "extension": extension,
        "path": selected,
    });
    if let ImageLocation::Http { url, .. } = location {
        v["url"] = Value::String(url.clone());
    }
    Ok(v)
}
