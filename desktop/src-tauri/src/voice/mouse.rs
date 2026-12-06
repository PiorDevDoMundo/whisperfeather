//! The side mouse buttons as the trigger for talking to Feather. On Windows a low-level mouse hook
//! watches for the chosen button (XBUTTON1, "back", is mouse 4; XBUTTON2, "forward", is mouse 5)
//! and swallows it, so the browser does not also go back a page. The hook only reads which button
//! went down or up; it records nothing else about the mouse. Other systems have no mouse trigger.

use tauri::AppHandle;

/// Which side button the hook answers to, from the `voiceTrigger` setting.
pub fn button_for(trigger: &str) -> u16 {
    match trigger {
        "mouse4" => 1,
        "mouse5" => 2,
        _ => 0,
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::OnceLock;

    use tauri::{AppHandle, Manager};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, SetWindowsHookExW, MSG, MSLLHOOKSTRUCT, WH_MOUSE_LL, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    use crate::controller::PromptController;

    /// 0 for none, 1 for XBUTTON1, 2 for XBUTTON2.
    static BUTTON: AtomicU16 = AtomicU16::new(0);
    /// `true` for a press, `false` for a release.
    static EVENTS: OnceLock<Sender<bool>> = OnceLock::new();
    /// Set by `SendInput` and other synthetic input.
    const LLMHF_INJECTED: u32 = 0x1;

    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let message = wparam.0 as u32;
            if message == WM_XBUTTONDOWN || message == WM_XBUTTONUP {
                // SAFETY: for WH_MOUSE_LL, lparam points to an MSLLHOOKSTRUCT for this call.
                let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
                let button = (info.mouseData >> 16) as u16;
                let wanted = BUTTON.load(Ordering::Relaxed);
                if wanted != 0 && button == wanted && info.flags & LLMHF_INJECTED == 0 {
                    // The hook must return quickly or Windows drops it, so the work happens elsewhere.
                    if let Some(events) = EVENTS.get() {
                        let _ = events.send(message == WM_XBUTTONDOWN);
                    }
                    return LRESULT(1);
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    pub fn install(app: AppHandle) {
        let (sender, receiver) = mpsc::channel::<bool>();
        if EVENTS.set(sender).is_err() {
            return;
        }
        // Presses reach the panel on the main thread, as the keyboard shortcut does.
        let _ = std::thread::Builder::new().name("feather-mouse-events".into()).spawn(move || {
            for pressed in receiver {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let controller = handle.state::<PromptController>();
                    if pressed {
                        controller.voice_button_down();
                    } else {
                        controller.voice_button_up();
                    }
                });
            }
        });
        // A low-level hook calls back on the thread that installed it, which must pump messages.
        let _ = std::thread::Builder::new().name("feather-mouse-hook".into()).spawn(|| unsafe {
            let module = GetModuleHandleW(PCWSTR::null()).ok().map(|module| HINSTANCE(module.0));
            if let Err(error) = SetWindowsHookExW(WH_MOUSE_LL, Some(hook), module, 0) {
                eprintln!("Feather: the mouse button trigger is unavailable: {error}");
                return;
            }
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {}
        });
    }

    pub fn set_button(button: u16) {
        BUTTON.store(button, Ordering::Relaxed);
    }
}

#[cfg(not(windows))]
mod imp {
    use tauri::AppHandle;

    pub fn install(_app: AppHandle) {}

    pub fn set_button(_button: u16) {}
}

/// Starts watching the side mouse buttons. Call once at launch.
pub fn install(app: AppHandle) {
    imp::install(app);
}

/// Follows the `voiceTrigger` setting.
pub fn apply(trigger: &str) {
    imp::set_button(button_for(trigger));
}

/// Whether this system can use a mouse button as the trigger.
pub const SUPPORTED: bool = cfg!(windows);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_map_to_side_buttons() {
        assert_eq!(button_for("mouse4"), 1);
        assert_eq!(button_for("mouse5"), 2);
        assert_eq!(button_for("shortcut"), 0);
        assert_eq!(button_for("off"), 0);
    }
}
