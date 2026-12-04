//! The speech-to-text models Feather can download, and where they live on this computer. The
//! files are the GGUF builds Handy publishes on Hugging Face (`handy-computer/*-gguf`), pinned to
//! a revision and checked against their SHA-256 after download.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

use crate::i18n::t;
use crate::providers::stream::CLIENT;

pub struct VoiceModel {
    pub id: &'static str,
    pub name: &'static str,
    /// English; translated in the webview.
    pub description: &'static str,
    repository: &'static str,
    revision: &'static str,
    filename: &'static str,
    pub size: u64,
    sha256: &'static str,
}

/// Every model here understands Portuguese. Ordered from the smallest to the largest.
pub const MODELS: &[VoiceModel] = &[
    VoiceModel {
        id: "whisper-base",
        name: "Whisper Base",
        description: "Smallest and fastest. Good for short, clear instructions.",
        repository: "handy-computer/whisper-base-gguf",
        revision: "e0f69524f648720eca44c024d1d0dbb7027d1fa0",
        filename: "whisper-base-Q8_0.gguf",
        size: 84_962_880,
        sha256: "81c069428bc8a24551a8169cf31cf09bcfd9d4cf50389ae281323c9aa9648c81",
    },
    VoiceModel {
        id: "whisper-small",
        name: "Whisper Small",
        description: "Recommended. Fast on any computer and accurate in Portuguese.",
        repository: "handy-computer/whisper-small-gguf",
        revision: "c0214bd34be9296695486f838e0142f900803159",
        filename: "whisper-small-Q8_0.gguf",
        size: 269_751_136,
        sha256: "9b9c8811bbcc82a7766f0fb0925614bdacb0923b2cc630daeac17108b655b860",
    },
    VoiceModel {
        id: "parakeet-tdt-0.6b-v3",
        name: "Parakeet V3",
        description: "Very fast and accurate in 25 European languages, Portuguese included.",
        repository: "handy-computer/parakeet-tdt-0.6b-v3-gguf",
        revision: "85ac09ea12fc4b1112fa76810059364bc6adc9de",
        filename: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
        size: 739_508_576,
        sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
    },
    VoiceModel {
        id: "whisper-large-v3-turbo",
        name: "Whisper Large V3 Turbo",
        description: "Most accurate, in almost any language. Slower without a fast processor.",
        repository: "handy-computer/whisper-large-v3-turbo-gguf",
        revision: "5eaf945c7978e564bae5b28a5b1639dd93c2bfb1",
        filename: "whisper-large-v3-turbo-Q8_0.gguf",
        size: 886_381_760,
        sha256: "b2e30cc286bc9f3aba4db9099fc7403543497c05ce7100d0d83091ddfd25a183",
    },
];

pub const DEFAULT_MODEL: &str = "whisper-small";

pub fn find(id: &str) -> Option<&'static VoiceModel> {
    MODELS.iter().find(|model| model.id == id)
}

impl VoiceModel {
    fn url(&self) -> String {
        format!("https://huggingface.co/{}/resolve/{}/{}", self.repository, self.revision, self.filename)
    }
}

pub fn models_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join("voice-models"))
}

fn file_path(app: &AppHandle, model: &VoiceModel) -> Option<PathBuf> {
    models_dir(app).map(|dir| dir.join(model.filename))
}

/// The model's file when it has been downloaded in full.
pub fn installed_path(app: &AppHandle, id: &str) -> Option<PathBuf> {
    let model = find(id)?;
    let path = file_path(app, model)?;
    let size = std::fs::metadata(&path).ok()?.len();
    (size == model.size).then_some(path)
}

/// What Settings shows for one model.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelView {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    size: u64,
    installed: bool,
    /// Bytes downloaded so far while a download runs.
    downloading: Option<u64>,
}

pub fn views(app: &AppHandle) -> Vec<ModelView> {
    let active = DOWNLOADS.lock().expect("downloads lock");
    MODELS
        .iter()
        .map(|model| ModelView {
            id: model.id,
            name: model.name,
            description: model.description,
            size: model.size,
            installed: installed_path(app, model.id).is_some(),
            downloading: active.get(model.id).map(|download| download.progress.load()),
        })
        .collect()
}

// MARK: Downloads

struct Download {
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
}

#[derive(Default)]
struct Progress(std::sync::atomic::AtomicU64);

impl Progress {
    fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

static DOWNLOADS: LazyLock<Mutex<HashMap<&'static str, Download>>> = LazyLock::new(Default::default);

/// Sent to the Settings window as `voice-download` while a model downloads.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadEvent {
    id: &'static str,
    downloaded: u64,
    total: u64,
    finished: bool,
    error: Option<String>,
}

pub async fn download(app: AppHandle, id: String) -> Result<(), String> {
    let model = find(&id).ok_or_else(|| t("Unknown voice model."))?;
    if installed_path(&app, model.id).is_some() {
        return Ok(());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(Progress::default());
    {
        let mut active = DOWNLOADS.lock().expect("downloads lock");
        if active.contains_key(model.id) {
            return Ok(());
        }
        active.insert(model.id, Download { cancel: cancel.clone(), progress: progress.clone() });
    }
    let result = fetch(&app, model, &cancel, &progress).await;
    DOWNLOADS.lock().expect("downloads lock").remove(model.id);
    let error = match &result {
        Err(message) if message != CANCELLED => Some(message.clone()),
        _ => None,
    };
    let _ = app.emit(
        "voice-download",
        DownloadEvent { id: model.id, downloaded: progress.load(), total: model.size, finished: true, error: error.clone() },
    );
    match result {
        Err(message) if message == CANCELLED => Ok(()),
        other => other,
    }
}

const CANCELLED: &str = "cancelled";

async fn fetch(app: &AppHandle, model: &'static VoiceModel, cancel: &AtomicBool, progress: &Progress) -> Result<(), String> {
    let path = file_path(app, model).ok_or_else(|| t("Feather could not find a folder to keep voice models in."))?;
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    std::fs::create_dir_all(&dir).map_err(|error| t("Feather could not save the voice model: {error}").replace("{error}", &error.to_string()))?;
    let partial = path.with_extension("gguf.part");
    let failed = |error: String| t("The voice model could not be downloaded: {error}").replace("{error}", &error);

    let response = CLIENT.get(model.url()).send().await.map_err(|error| failed(error.to_string()))?;
    if !response.status().is_success() {
        return Err(failed(format!("HTTP {}", response.status().as_u16())));
    }
    let mut file = std::fs::File::create(&partial).map_err(|error| failed(error.to_string()))?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut published = Instant::now();
    let mut body = response.bytes_stream();
    let outcome: Result<(), String> = async {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_owned());
            }
            // A stalled connection fails instead of waiting forever.
            let chunk = match tokio::time::timeout(Duration::from_secs(60), body.next()).await {
                Err(_) => return Err(failed(t("the connection stopped responding"))),
                Ok(None) => break,
                Ok(Some(Err(error))) => return Err(failed(error.to_string())),
                Ok(Some(Ok(chunk))) => chunk,
            };
            file.write_all(&chunk).map_err(|error| failed(error.to_string()))?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            progress.0.store(downloaded, Ordering::Relaxed);
            if published.elapsed() >= Duration::from_millis(200) {
                published = Instant::now();
                let _ = app.emit(
                    "voice-download",
                    DownloadEvent { id: model.id, downloaded, total: model.size, finished: false, error: None },
                );
            }
        }
        file.flush().map_err(|error| failed(error.to_string()))?;
        let digest: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        if downloaded != model.size || digest != model.sha256 {
            return Err(failed(t("the file arrived damaged. Try again.")));
        }
        Ok(())
    }
    .await;
    drop(file);
    match outcome {
        Ok(()) => std::fs::rename(&partial, &path).map_err(|error| failed(error.to_string())),
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            Err(error)
        }
    }
}

pub fn cancel_download(id: &str) {
    if let Some(download) = DOWNLOADS.lock().expect("downloads lock").get(id) {
        download.cancel.store(true, Ordering::Relaxed);
    }
}

pub fn delete(app: &AppHandle, id: &str) -> Result<(), String> {
    let model = find(id).ok_or_else(|| t("Unknown voice model."))?;
    let Some(path) = file_path(app, model) else { return Ok(()) };
    super::engine::unload();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(t("Feather could not delete the voice model: {error}").replace("{error}", &error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_model_exists_and_ids_are_unique() {
        assert!(find(DEFAULT_MODEL).is_some());
        let mut ids: Vec<_> = MODELS.iter().map(|model| model.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MODELS.len());
    }

    #[test]
    fn urls_are_pinned_to_a_revision() {
        let url = find("whisper-small").unwrap().url();
        assert_eq!(
            url,
            "https://huggingface.co/handy-computer/whisper-small-gguf/resolve/c0214bd34be9296695486f838e0142f900803159/whisper-small-Q8_0.gguf"
        );
        for model in MODELS {
            assert_eq!(model.sha256.len(), 64, "{}", model.id);
        }
    }
}
