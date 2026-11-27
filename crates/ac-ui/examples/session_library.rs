//! Headless adapter to the production session library; no app or transport.
#[allow(dead_code)]
#[path = "../src/local_scenes.rs"]
mod local_scenes;
#[path = "../src/session_library.rs"]
mod session_library;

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
    SaveLast {
        serial: String,
        expected: Option<Value>,
        value: Value,
    },
    Remember {
        serial: String,
        path: PathBuf,
    },
    ReadRecent {
        serial: String,
        path: PathBuf,
    },
}

fn run() -> Result<Value, String> {
    let mut args = std::env::args_os().skip(1);
    let directory = PathBuf::from(
        args.next()
            .ok_or("usage: session_library DIRECTORY < REQUEST.json")?,
    );
    if args.next().is_some() || !directory.is_absolute() {
        return Err("One absolute session library directory is required".into());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(1_500_001)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 1_500_000 {
        return Err("Session library request exceeds its limit".into());
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let value = match request {
        Request::Load { serial } => {
            serde_json::to_value(session_library::load(&directory, &serial)?)
        }
        Request::SaveLast {
            serial,
            expected,
            value,
        } => serde_json::to_value(session_library::save_last(
            &directory, &serial, expected, value,
        )?),
        Request::Remember { serial, path } => {
            serde_json::to_value(session_library::remember(&directory, &serial, &path)?)
        }
        Request::ReadRecent { serial, path } => {
            serde_json::to_value(session_library::read_recent(&directory, &serial, &path)?)
        }
    };
    value.map_err(|e| e.to_string())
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
