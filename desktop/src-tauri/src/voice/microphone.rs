//! Microphone capture for push-to-talk, through Handy's `handy-recorder`. One thread owns the
//! recorder, so a start always finishes before the stop that follows it, however quickly the key
//! is released. The microphone is open only while the shortcut is held.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex};

use handy_recorder::{AudioChunk, Recorder, RecorderConfig, Sink};

use crate::i18n::t;

/// 16 kHz mono, what speech models take.
pub const SAMPLE_RATE: usize = 16_000;
/// A recording stops growing after two minutes.
const MAX_SAMPLES: usize = 120 * SAMPLE_RATE;

/// What the panel shows while recording: whether audio is flowing, and how loud it is.
#[derive(Default)]
pub struct Meter {
    level: AtomicU32,
    flowing: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Meter {
    /// The loudness of the last chunk, 0 to 1.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn is_flowing(&self) -> bool {
        self.flowing.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn fail(&self, message: String) {
        *self.error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message);
    }
}

pub struct Recording {
    pub samples: Vec<f32>,
    /// The loudest chunk's RMS, to tell silence from speech.
    pub peak: f32,
}

struct VoiceSink {
    samples: Vec<f32>,
    peak: f32,
    meter: Arc<Meter>,
}

impl Sink for VoiceSink {
    fn process_chunk(&mut self, chunk: AudioChunk<'_>) {
        let real = &chunk.samples[..chunk.valid_frames * chunk.channels as usize];
        if real.is_empty() {
            return;
        }
        let rms = (real.iter().map(|sample| sample * sample).sum::<f32>() / real.len() as f32).sqrt();
        self.peak = self.peak.max(rms);
        // Speech sits around 0.02–0.2 RMS; scale it so the meter moves visibly.
        let level = (rms * 8.0).min(1.0);
        self.meter.level.store(level.to_bits(), Ordering::Relaxed);
        self.meter.flowing.store(true, Ordering::Relaxed);
        let room = MAX_SAMPLES.saturating_sub(self.samples.len());
        self.samples.extend_from_slice(&real[..real.len().min(room)]);
    }
}

enum Command {
    Start { device: Option<String>, meter: Arc<Meter> },
    Stop { reply: Sender<Result<Recording, String>> },
    Cancel,
}

static COMMANDS: LazyLock<Mutex<Option<Sender<Command>>>> = LazyLock::new(|| Mutex::new(None));

fn send(command: Command) -> bool {
    let mut commands = COMMANDS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if commands.is_none() {
        let (sender, receiver) = mpsc::channel::<Command>();
        let spawned = std::thread::Builder::new().name("feather-microphone".into()).spawn(move || {
            let mut recorder: Option<Recorder<VoiceSink>> = None;
            for command in receiver {
                match command {
                    Command::Start { device, meter } => {
                        // A recording left over from a lost stop is discarded.
                        recorder = None;
                        let config = RecorderConfig { device, ..RecorderConfig::speech() };
                        let failure_meter = meter.clone();
                        let opened = Recorder::open_with_failure_handler(config, move |error| {
                            failure_meter.fail(t("The microphone stopped working: {error}").replace("{error}", &error.to_string()));
                        });
                        match opened {
                            Ok(opened) => {
                                let sink = VoiceSink { samples: Vec::with_capacity(10 * SAMPLE_RATE), peak: 0.0, meter: meter.clone() };
                                match opened.start(sink) {
                                    Ok(()) => recorder = Some(opened),
                                    Err(error) => meter.fail(microphone_error(&error.error)),
                                }
                            }
                            Err(error) => meter.fail(microphone_error(&error)),
                        }
                    }
                    Command::Stop { reply } => {
                        let result = match recorder.take() {
                            Some(open) => match open.stop() {
                                Ok(stopped) => Ok(Recording { samples: stopped.sink.samples, peak: stopped.sink.peak }),
                                Err(error) => Err(microphone_error(&error)),
                            },
                            None => Err(t("The microphone did not start.")),
                        };
                        // Dropping the recorder closes the microphone.
                        let _ = reply.send(result);
                    }
                    Command::Cancel => recorder = None,
                }
            }
        });
        if spawned.is_err() {
            return false;
        }
        *commands = Some(sender);
    }
    commands.as_ref().is_some_and(|sender| sender.send(command).is_ok())
}

fn microphone_error(error: &handy_recorder::Error) -> String {
    t("Feather could not use the microphone: {error}").replace("{error}", &error.to_string())
}

/// Opens the microphone and starts recording. Returns at once; the meter reports progress.
pub fn start(device: Option<String>) -> Arc<Meter> {
    let meter = Arc::new(Meter::default());
    if !send(Command::Start { device, meter: meter.clone() }) {
        meter.fail(t("Feather could not use the microphone."));
    }
    meter
}

/// Stops recording and closes the microphone. The stop is queued right away, behind the start
/// before it and ahead of any later one; `Stopping::wait` blocks until the audio is ready.
pub fn stop() -> Stopping {
    let (reply, result) = mpsc::channel();
    let sent = send(Command::Stop { reply });
    Stopping(sent.then_some(result))
}

pub struct Stopping(Option<mpsc::Receiver<Result<Recording, String>>>);

impl Stopping {
    pub fn wait(self) -> Result<Recording, String> {
        self.0
            .and_then(|result| result.recv().ok())
            .unwrap_or_else(|| Err(t("Feather could not use the microphone.")))
    }
}

/// Discards the recording and closes the microphone.
pub fn cancel() {
    send(Command::Cancel);
}

/// The microphones Settings offers, as (id, name). The system default comes first.
pub fn devices() -> Vec<(String, String)> {
    let Ok(mut devices) = handy_recorder::list_input_devices() else { return Vec::new() };
    devices.retain(|device| !device.is_monitor);
    devices.sort_by_key(|device| !device.is_default);
    devices.into_iter().map(|device| (device.id, device.name)).collect()
}
