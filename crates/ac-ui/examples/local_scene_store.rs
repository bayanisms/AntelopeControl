//! Headless CLI for the production local scene file store. No app or transport.
#[path = "../src/local_scenes.rs"]
mod local_scenes;

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Load {
        serial: String,
    },
    Edit {
        serial: String,
        changes: Vec<local_scenes::Change>,
    },
    Migrate {
        serial: String,
        legacy: Value,
    },
}

fn run() -> Result<local_scenes::Scenes, String> {
    let mut args = std::env::args_os().skip(1);
    let directory = std::path::PathBuf::from(
        args.next()
            .ok_or("usage: local_scene_store DIRECTORY < REQUEST.json")?,
    );
    if args.next().is_some() || !directory.is_absolute() {
        return Err("One absolute local scene directory is required".into());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(4_500_001)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4_500_000 {
        return Err("Local scene request exceeds its size limit".into());
    }
    match serde_json::from_slice::<Request>(&bytes).map_err(|e| e.to_string())? {
        Request::Load { serial } => local_scenes::load(&directory, &serial),
        Request::Edit { serial, changes } => local_scenes::edit(&directory, &serial, &changes),
        Request::Migrate { serial, legacy } => local_scenes::migrate(&directory, &serial, legacy),
    }
}

fn main() {
    let (value, exit) = match run() {
        Ok(document) => (
            json!({"ok":true,"document":document,"hardware_io":false,"computer_use":false}),
            0,
        ),
        Err(error) => (
            json!({"ok":false,"error":error,"hardware_io":false,"computer_use":false}),
            1,
        ),
    };
    let output = serde_json::to_vec(&value).expect("JSON response");
    let _ = std::io::stdout()
        .write_all(&output)
        .and_then(|_| std::io::stdout().write_all(b"\n"));
    std::process::exit(exit);
}
