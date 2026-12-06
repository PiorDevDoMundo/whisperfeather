//! Talking to Feather: hold the shortcut, say the instruction, and release. Feather records the
//! microphone with Handy's recorder, transcribes on this computer with Handy's speech engine
//! (transcribe.cpp), and sends the text as the instruction. Audio never leaves the computer and
//! is discarded once it has been transcribed.

pub mod engine;
pub mod microphone;
pub mod models;
pub mod mouse;

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, State};

use crate::settings::{key, SettingsStore};

/// What starts talking: the back or forward side button of the mouse, holding Feather's shortcut,
/// or nothing.
pub const TRIGGERS: [&str; 4] = ["mouse4", "mouse5", "shortcut", "off"];
pub const DEFAULT_TRIGGER: &str = "mouse4";

/// Languages Settings offers for dictation. `auto` lets the model detect it.
pub const LANGUAGES: [&str; 6] = ["auto", "pt", "en", "es", "fr", "it"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceInfo {
    models: Vec<models::ModelView>,
    devices: Vec<Device>,
    /// Whether a side mouse button can start talking on this system.
    mouse_trigger: bool,
}

#[tauri::command]
pub async fn voice_info(app: AppHandle) -> VoiceInfo {
    // Listing devices can take a moment on Windows.
    let devices = tauri::async_runtime::spawn_blocking(microphone::devices).await.unwrap_or_default();
    VoiceInfo {
        models: models::views(&app),
        devices: devices.into_iter().map(|(id, name)| Device { id, name }).collect(),
        mouse_trigger: mouse::SUPPORTED,
    }
}

/// Downloads a model; once it is in place and the chosen model isn't, it becomes the one in use.
#[tauri::command]
pub async fn voice_download(app: AppHandle, store: State<'_, SettingsStore>, id: String) -> Result<(), String> {
    models::download(app.clone(), id.clone()).await?;
    let chosen = store.current().voice_model;
    if models::installed_path(&app, &id).is_some() && models::installed_path(&app, &chosen).is_none() {
        store.set(key::VOICE_MODEL, Value::String(id))?;
        let _ = app.emit("settings-changed", ());
    }
    Ok(())
}

#[tauri::command]
pub fn voice_cancel_download(id: String) {
    models::cancel_download(&id);
}

#[tauri::command]
pub fn voice_delete_model(app: AppHandle, id: String) -> Result<(), String> {
    models::delete(&app, &id)
}
