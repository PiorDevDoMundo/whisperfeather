//! Runs the speech-to-text model on one dedicated thread, as Handy's transcription worker does.
//! The model stays loaded between uses and is freed after a few idle minutes.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use transcribe_cpp::{Model, RunOptions, Session};

use crate::i18n::t;

/// How long a loaded model stays in memory without being used.
const IDLE_UNLOAD: Duration = Duration::from_secs(5 * 60);

enum Job {
    /// Loads the model ahead of time, while the user is still speaking.
    Preload(PathBuf),
    Transcribe { path: PathBuf, pcm: Vec<f32>, language: String, reply: Sender<Result<String, String>> },
    Unload,
}

struct Loaded {
    path: PathBuf,
    session: Session,
    languages: Vec<String>,
}

static JOBS: LazyLock<Mutex<Option<Sender<Job>>>> = LazyLock::new(|| Mutex::new(None));

fn send(job: Job) -> bool {
    let mut jobs = JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if jobs.is_none() {
        let (sender, receiver) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("feather-voice".into()).spawn(move || {
            // A no-op in the static build this app uses; kept for a dynamic-backends build.
            let _ = transcribe_cpp::init_backends_default();
            let mut loaded: Option<Loaded> = None;
            loop {
                match receiver.recv_timeout(IDLE_UNLOAD) {
                    Ok(Job::Preload(path)) => {
                        if let Err(error) = ensure_loaded(&mut loaded, &path) {
                            eprintln!("Feather: the voice model could not be loaded: {error}");
                        }
                    }
                    Ok(Job::Transcribe { path, pcm, language, reply }) => {
                        let result = ensure_loaded(&mut loaded, &path).and_then(|model| run(model, &pcm, &language));
                        let _ = reply.send(result);
                    }
                    Ok(Job::Unload) | Err(RecvTimeoutError::Timeout) => loaded = None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        if spawned.is_err() {
            return false;
        }
        *jobs = Some(sender);
    }
    jobs.as_ref().is_some_and(|sender| sender.send(job).is_ok())
}

fn ensure_loaded<'a>(loaded: &'a mut Option<Loaded>, path: &Path) -> Result<&'a mut Loaded, String> {
    if loaded.as_ref().is_some_and(|model| model.path != path) {
        *loaded = None;
    }
    if loaded.is_none() {
        let failed = |error: transcribe_cpp::Error| t("The voice model could not be loaded: {error}").replace("{error}", &error.to_string());
        let model = Model::load(path).map_err(failed)?;
        let languages = model.capabilities().map(|capabilities| capabilities.languages).unwrap_or_default();
        let session = model.session().map_err(failed)?;
        *loaded = Some(Loaded { path: path.to_path_buf(), session, languages });
    }
    Ok(loaded.as_mut().expect("loaded above"))
}

fn run(model: &mut Loaded, pcm: &[f32], language: &str) -> Result<String, String> {
    let options = RunOptions { language: supported_language(language, &model.languages), ..Default::default() };
    let transcript = model
        .session
        .run(pcm, &options)
        .map_err(|error| t("Feather could not understand the audio: {error}").replace("{error}", &error.to_string()))?;
    Ok(clean(&transcript.text))
}

/// The model's own code for `requested`, or `None` to let the model detect the language. A model
/// that does not list the language would reject it.
pub fn supported_language(requested: &str, supported: &[String]) -> Option<String> {
    if requested.is_empty() || requested == "auto" {
        return None;
    }
    let requested = requested.to_lowercase();
    supported
        .iter()
        .find(|code| {
            let code = code.to_lowercase();
            code == requested || code.starts_with(&format!("{requested}-")) || code.starts_with(&format!("{requested}_"))
        })
        .cloned()
}

/// Drops what speech models write for silence or noise, such as `[BLANK_AUDIO]` or `(music)`.
pub fn clean(text: &str) -> String {
    let mut kept = String::new();
    let mut depth = 0usize;
    for character in text.chars() {
        match character {
            '[' | '(' | '<' => depth += 1,
            ']' | ')' | '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => kept.push(character),
            _ => {}
        }
    }
    let collapsed = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    // Only punctuation left means nothing was said.
    if collapsed.chars().any(char::is_alphanumeric) {
        collapsed
    } else {
        String::new()
    }
}

pub fn preload(path: PathBuf) {
    send(Job::Preload(path));
}

pub fn unload() {
    send(Job::Unload);
}

/// Transcribes 16 kHz mono audio. Blocks until the model has finished.
pub fn transcribe(path: PathBuf, pcm: Vec<f32>, language: String) -> Result<String, String> {
    let (reply, result) = mpsc::channel();
    if !send(Job::Transcribe { path, pcm, language, reply }) {
        return Err(t("Feather could not start speech recognition."));
    }
    result.recv().unwrap_or_else(|_| Err(t("Feather could not start speech recognition.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_match_the_codes_the_model_lists() {
        let whisper = vec!["en".to_owned(), "pt".to_owned()];
        assert_eq!(supported_language("pt", &whisper), Some("pt".into()));
        assert_eq!(supported_language("auto", &whisper), None);
        assert_eq!(supported_language("es", &whisper), None);
        let regional = vec!["en-US".to_owned(), "pt-BR".to_owned()];
        assert_eq!(supported_language("pt", &regional), Some("pt-BR".into()));
    }

    #[test]
    fn silence_markers_are_dropped() {
        assert_eq!(clean(" [BLANK_AUDIO] "), "");
        assert_eq!(clean("(música)"), "");
        assert_eq!(clean("..."), "");
        assert_eq!(clean("  Responda que eu posso amanhã [risos] às 14h. "), "Responda que eu posso amanhã às 14h.");
    }
}
