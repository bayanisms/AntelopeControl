//! Optional user-owned cabinet data. Normal USB operation has no dependency on it.
use ac_device::afx_config::cabinet_data;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Emitter;

static DOWNLOADING: AtomicBool = AtomicBool::new(false);

struct DownloadGuard;
impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOADING.store(false, Ordering::Release);
    }
}

#[derive(Serialize)]
pub struct Status {
    pub available: bool,
    pub message: String,
}

#[tauri::command(async)]
pub fn cabinet_data_status() -> Status {
    match cabinet_data::resolve() {
        Ok(_) => Status {
            available: true,
            message: "Cabinet models are ready. Model data stays on this computer.".into(),
        },
        Err(message) => Status {
            available: false,
            message,
        },
    }
}

#[tauri::command]
pub async fn download_cabinet_data(app: tauri::AppHandle) -> Result<Status, String> {
    if DOWNLOADING.swap(true, Ordering::AcqRel) {
        return Err(
            "Cabinet data is already downloading. You can continue using the other controls."
                .into(),
        );
    }
    // The worker owns this guard even if its caller/window goes away.
    let guard = DownloadGuard;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        cabinet_data::download(|progress| {
            let _ = app.emit("ac-cabinet-download-progress", progress);
        })?;
        Ok(cabinet_data_status())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn import_cabinet_data(app: tauri::AppHandle) -> Result<Status, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(crate::session_picker::choose_cabinet());
    })
    .map_err(|e| e.to_string())?;
    let selected = rx.await.map_err(|e| e.to_string())??;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(path) = selected {
            cabinet_data::import(&path)?;
        }
        Ok(cabinet_data_status())
    })
    .await
    .map_err(|e| e.to_string())?
}
