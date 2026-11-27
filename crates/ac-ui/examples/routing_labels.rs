//! File-only adapter to the production routing-label store. No GUI or transport.
#[allow(dead_code)]
#[path = "../src/local_scenes.rs"]
mod local_scenes;
#[path = "../src/routing_labels.rs"]
mod routing_labels;

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Load {
        serial: String,
    },
    Edit {
        serial: String,
        changes: Vec<routing_labels::Change>,
    },
}

fn run() -> Result<Value, String> {
    let mut args = std::env::args_os().skip(1);
    let directory = PathBuf::from(
        args.next()
            .ok_or("usage: routing_labels DIRECTORY < REQUEST.json")?,
    );
    if args.next().is_some() || !directory.is_absolute() {
        return Err("One absolute routing-label directory is required".into());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(1_100_001)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 1_100_000 {
        return Err("Routing-label request exceeds its limit".into());
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let library = match request {
        Request::Load { serial } => routing_labels::load(&directory, &serial)?,
        Request::Edit { serial, changes } => routing_labels::edit(&directory, &serial, &changes)?,
    };
    serde_json::to_value(library).map_err(|e| e.to_string())
}

fn main() {
    let (response, status) = match run() {
        Ok(document) => (
            json!({"ok":true,"document":document,"hardware_io":false,"computer_use":false}),
            0,
        ),
        Err(error) => (
            json!({"ok":false,"error":error,"hardware_io":false,"computer_use":false}),
            1,
        ),
    };
    let bytes = serde_json::to_vec(&response).expect("JSON result");
    let _ = std::io::stdout()
        .write_all(&bytes)
        .and_then(|_| std::io::stdout().write_all(b"\n"));
    std::process::exit(status);
}
