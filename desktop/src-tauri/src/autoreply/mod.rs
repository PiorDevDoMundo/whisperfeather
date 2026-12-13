//! One-button replies: the trigger (a side mouse button, or the shortcut) reads the focused window,
//! writes the reply with the support guidelines in `skill.md`, and pastes it into the focused
//! field. No panel opens; a small pill at the bottom of the screen says what is happening and
//! never takes focus. As with the panel, nothing is captured until the trigger is pressed, and the
//! captured context is dropped once the reply is pasted.

pub mod mouse;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize};

use crate::core::context::{ContextOptions, ScreenContext};
use crate::core::pkce;
use crate::core::prompt::{self, Mode, RequestInput};
use crate::core::reply::Reply;
use crate::credentials;
use crate::i18n::t;
use crate::insert;
use crate::platform::{self, Target};
use crate::providers::{stream, Provider};
use crate::settings::{Connection, Settings, SettingsStore};
use crate::shell;

pub const PILL_LABEL: &str = "pill";
const PILL_WIDTH: f64 = 320.0;
const PILL_HEIGHT: f64 = 48.0;
/// Space between the pill and the bottom of the screen's work area, in logical pixels.
const PILL_INSET: f64 = 28.0;
/// How long the pill stays after the reply is pasted, or after an error.
const DONE_FOR: Duration = Duration::from_millis(1_400);
const ERROR_FOR: Duration = Duration::from_millis(4_000);

/// The support guidelines every automatic reply follows.
pub const SKILL: &str = include_str!("skill.md");

/// What the reply is asked to be. The screen and the guidelines supply the rest.
const INSTRUCTION: &str = "Reply to the latest message in the conversation on screen, as my next message, following my support guidelines. If there is no conversation, write what fits in the focused field.";

/// What starts a reply, from the `autoReplyTrigger` setting.
pub const TRIGGERS: [&str; 3] = ["mouse4", "mouse5", "shortcut"];
pub const DEFAULT_TRIGGER: &str = "mouse4";

#[derive(Default)]
pub struct AutoReply {
    task: Mutex<Option<JoinHandle<()>>>,
    busy: AtomicBool,
    /// Counts runs, so a late timer only hides the pill of its own run.
    run: AtomicU64,
}

/// What the pill shows.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PillState {
    text: String,
    /// "working", "done", or "error".
    kind: &'static str,
}

/// The trigger was pressed: starts a reply, or cancels the one being written.
pub fn trigger(app: &AppHandle) {
    let state = app.state::<AutoReply>();
    if state.busy.swap(false, Ordering::SeqCst) {
        if let Some(task) = state.task.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            task.abort();
        }
        let run = state.run.fetch_add(1, Ordering::SeqCst) + 1;
        show_pill(app, None, "error", t("Cancelled."));
        hide_pill_later(app.clone(), run, DONE_FOR);
        return;
    }
    let run = state.run.fetch_add(1, Ordering::SeqCst) + 1;
    // The window to reply in is the one in front when the button is pressed.
    let Some(target) = platform::foreground_target() else {
        fail(app, run, None, t("Click in the field where the reply should go, then press the button again."));
        return;
    };
    if !shell::has_credentials(app) {
        fail(app, run, None, t("Connect Feather to a model in Settings first."));
        shell::show_settings(app);
        return;
    }
    let settings = app.state::<SettingsStore>().current();
    state.busy.store(true, Ordering::SeqCst);
    let handle = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let outcome = reply(&handle, run, &target, &settings).await;
        let state = handle.state::<AutoReply>();
        if state.run.load(Ordering::SeqCst) != run {
            return;
        }
        state.busy.store(false, Ordering::SeqCst);
        match outcome {
            Ok(message) => {
                show_pill(&handle, None, "done", message);
                hide_pill_later(handle.clone(), run, DONE_FOR);
            }
            Err(message) => fail(&handle, run, None, message),
        }
    });
    *state.task.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task);
}

/// Reads the window, writes the reply, and pastes it. Returns what the pill says at the end.
async fn reply(app: &AppHandle, run: u64, target: &Target, settings: &Settings) -> Result<String, String> {
    let include_screenshot = settings.include_screenshot;
    let capture_target = target.clone();
    let (snapshot, screenshot) = tauri::async_runtime::spawn_blocking(move || {
        let snapshot = platform::capture(&capture_target);
        let screenshot = include_screenshot.then(|| platform::screenshot_jpeg(&capture_target, snapshot.window_frame)).flatten();
        (snapshot, screenshot)
    })
    .await
    .map_err(|_| t("Feather could not read the screen."))?;
    if snapshot.focused_field_is_secure {
        return Err(t("Feather does not write into password fields."));
    }
    // The pill appears only now, so it can never be part of what was read.
    if app.state::<AutoReply>().run.load(Ordering::SeqCst) == run {
        show_pill(app, snapshot.window_frame.map(|frame| (frame.x, frame.y, frame.width, frame.height)), "working", t("Writing the reply…"));
    }
    let options = ContextOptions { include_window: screenshot.is_some(), ..ContextOptions::default() };
    let context = ScreenContext {
        app_name: target.app_name.clone(),
        app_id: target.app_id.clone(),
        window_title: snapshot.window_title,
        focused_text: snapshot.focused_text,
        selected_text: snapshot.selected_text,
        window_text: snapshot.window_text,
        window_text_was_truncated: snapshot.window_text_was_truncated,
        focus_is_in_text_field: snapshot.focus_is_in_text_field,
        screenshot_jpeg: screenshot,
    };
    let provider = provider(settings.connection, &settings.plus_base_url)?;
    let guidelines = guidelines(&settings.custom_instructions);
    let writing_preferences = settings.reply_style().writing_preferences(&guidelines);
    let session_id = pkce::random_string(16);
    let request = prompt::request(RequestInput {
        instruction: INSTRUCTION,
        context: &context,
        options,
        history: &[],
        model: &settings.model,
        session_id: &session_id,
        custom_instructions: &writing_preferences,
        mode: Mode::TypeAssist,
    });
    let mut text = String::new();
    let outcome = stream::generate(&provider, request, |chunk| text.push_str(chunk)).await;
    drop(context);
    let reply = Reply::parse(&text, Mode::TypeAssist).suggestion;
    if let Err(error) = outcome {
        if reply.is_empty() {
            return Err(error.message());
        }
    }
    if reply.trim().is_empty() {
        return Err(t("Feather found nothing to write here."));
    }
    if !platform::is_open(target) {
        insert::copy(&reply);
        return Ok(t("The window closed, so the reply was copied. Paste it with Ctrl+V."));
    }
    if !insert::can_paste() {
        insert::copy(&reply);
        return Ok(t("Copied. Paste it with Ctrl+V."));
    }
    let paste_target = target.clone();
    tauri::async_runtime::spawn_blocking(move || insert::paste(&reply, &paste_target))
        .await
        .map_err(|_| t("Feather could not paste the reply."))?;
    Ok(t("Reply pasted."))
}

/// The support guidelines, followed by anything added in Settings > Replies.
fn guidelines(custom_instructions: &str) -> String {
    let custom = custom_instructions.trim();
    if custom.is_empty() {
        SKILL.trim().to_owned()
    } else {
        format!("{}\n\n{custom}", SKILL.trim())
    }
}

fn provider(connection: Connection, plus_base_url: &str) -> Result<Provider, String> {
    match connection {
        Connection::OpenCodeGo => Ok(Provider::OpenCodeGo { api_key: credentials::api_key().unwrap_or_default() }),
        Connection::Claude => Ok(Provider::Claude { api_key: credentials::claude_api_key().unwrap_or_default() }),
        Connection::OpenAi => Ok(Provider::OpenAi { api_key: credentials::openai_api_key().unwrap_or_default() }),
        Connection::FeatherPlus => credentials::plus_token()
            .map(|token| Provider::FeatherPlus { token, base_url: plus_base_url.to_owned() })
            .ok_or_else(|| t("Sign in to Feather Plus in Settings.")),
    }
}

fn fail(app: &AppHandle, run: u64, frame: Option<(i32, i32, u32, u32)>, message: String) {
    show_pill(app, frame, "error", message);
    hide_pill_later(app.clone(), run, ERROR_FOR);
}

// MARK: Pill

/// Prepares the pill window: it never takes focus and lets clicks through to what is under it.
pub fn prepare_pill(app: &AppHandle) {
    if let Some(pill) = app.get_webview_window(PILL_LABEL) {
        let _ = pill.set_focusable(false);
        let _ = pill.set_ignore_cursor_events(true);
    }
}

/// Shows the pill at the bottom center of the screen that holds `frame`, or the one under the pointer.
fn show_pill(app: &AppHandle, frame: Option<(i32, i32, u32, u32)>, kind: &'static str, text: String) {
    let Some(pill) = app.get_webview_window(PILL_LABEL) else { return };
    let point = match frame {
        Some((x, y, width, height)) => (f64::from(x) + f64::from(width) / 2.0, f64::from(y) + f64::from(height) / 2.0),
        None => app.cursor_position().map(|position| (position.x, position.y)).unwrap_or((0.0, 0.0)),
    };
    let monitor = app.monitor_from_point(point.0, point.1).ok().flatten().or_else(|| app.primary_monitor().ok().flatten());
    if let Some(monitor) = monitor {
        let scale = monitor.scale_factor();
        let area = monitor.work_area();
        let width = (PILL_WIDTH * scale).round() as u32;
        let height = (PILL_HEIGHT * scale).round() as u32;
        let x = area.position.x + (area.size.width as i32 - width as i32) / 2;
        let y = area.position.y + area.size.height as i32 - height as i32 - (PILL_INSET * scale).round() as i32;
        let _ = pill.set_size(PhysicalSize::new(width, height));
        let _ = pill.set_position(PhysicalPosition::new(x, y));
    }
    let _ = app.emit_to(PILL_LABEL, "pill", PillState { text, kind });
    if !pill.is_visible().unwrap_or(false) {
        let _ = pill.show();
    }
}

fn hide_pill_later(app: AppHandle, run: u64, after: Duration) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(after).await;
        let state = app.state::<AutoReply>();
        if state.run.load(Ordering::SeqCst) == run && !state.busy.load(Ordering::SeqCst) {
            if let Some(pill) = app.get_webview_window(PILL_LABEL) {
                let _ = pill.hide();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guidelines_come_before_custom_instructions() {
        assert_eq!(guidelines("  "), SKILL.trim());
        let combined = guidelines("Sign as Ana.");
        assert!(combined.starts_with(SKILL.trim()));
        assert!(combined.ends_with("Sign as Ana."));
    }

    #[test]
    fn the_default_trigger_is_offered() {
        assert!(TRIGGERS.contains(&DEFAULT_TRIGGER));
    }
}
