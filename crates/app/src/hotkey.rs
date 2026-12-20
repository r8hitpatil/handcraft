//! Global hotkeys.
//!
//! * `Ctrl+Alt+Space` opens the popup for the selected text.
//! * `Ctrl+Alt+Z` undoes the last automatic fix.
//! * `Ctrl+Alt+H` hides or shows the pill.
//! * `Ctrl+Alt+P` pauses auto mode in the app being typed in.
//! * `Tab` accepts a waiting suggestion. It is only registered while a suggestion is
//!   showing, so the key behaves normally the rest of the time.

use std::cell::RefCell;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::bootstrap::runtime::{AppCommand, BackgroundRuntime};

struct Registered {
    manager: GlobalHotKeyManager,
    accept: HotKey,
    accept_on: bool,
}

thread_local! {
    static HOTKEYS: RefCell<Option<Registered>> = const { RefCell::new(None) };
}

/// Keeps the registered hotkeys alive for the lifetime of the GUI event loop.
pub struct HotkeyHandle;

/// Registers the hotkeys on the main thread and forwards presses to `rt`.
///
/// The event handler only sends an [`AppCommand`] and returns immediately.
pub fn register_global_hotkey(rt: &BackgroundRuntime) -> Result<HotkeyHandle, String> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|err| format!("Failed to initialize hotkey manager: {err}"))?;
    let ca = Some(Modifiers::CONTROL | Modifiers::ALT);
    let popup = HotKey::new(ca, Code::Space);
    manager
        .register(popup)
        .map_err(|err| format!("Failed to register Ctrl+Alt+Space: {err}"))?;

    let undo = HotKey::new(ca, Code::KeyZ);
    let restore = HotKey::new(ca, Code::KeyO);
    let hide = HotKey::new(ca, Code::KeyH);
    let pause = HotKey::new(ca, Code::KeyP);
    let toggle_engine = HotKey::new(ca, Code::KeyE);
    let toggle_auto = HotKey::new(ca, Code::KeyA);
    for (key, name) in [
        (undo, "Ctrl+Alt+Z"),
        (restore, "Ctrl+Alt+O"),
        (hide, "Ctrl+Alt+H"),
        (pause, "Ctrl+Alt+P"),
        (toggle_engine, "Ctrl+Alt+E"),
        (toggle_auto, "Ctrl+Alt+A"),
    ] {
        if let Err(err) = manager.register(key) {
            // Another app owns it; the rest still work.
            tracing::warn!(error = %err, hotkey = name, "hotkey unavailable");
        }
    }
    let accept = HotKey::new(None, Code::Tab);

    let ids = (
        popup.id(),
        undo.id(),
        restore.id(),
        hide.id(),
        pause.id(),
        accept.id(),
        toggle_engine.id(),
        toggle_auto.id(),
    );
    let sender = rt.sender();
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state != HotKeyState::Pressed {
            return;
        }
        let cmd = if event.id == ids.0 {
            AppCommand::HotkeyPressed
        } else if event.id == ids.1 {
            AppCommand::UndoAuto
        } else if event.id == ids.2 {
            AppCommand::RestoreOriginal
        } else if event.id == ids.3 {
            AppCommand::TogglePill
        } else if event.id == ids.4 {
            AppCommand::PauseCurrentApp
        } else if event.id == ids.5 {
            AppCommand::AcceptSuggestion
        } else if event.id == ids.6 {
            AppCommand::ToggleEngine
        } else if event.id == ids.7 {
            AppCommand::ToggleAuto
        } else {
            return;
        };
        // Intentionally ignore: channel only closes during shutdown.
        let _ = sender.send(cmd);
    }));

    HOTKEYS.with(|h| {
        *h.borrow_mut() = Some(Registered {
            manager,
            accept,
            accept_on: false,
        });
    });
    Ok(HotkeyHandle)
}

/// Turns the `Tab` accept shortcut on or off. Must be called on the main thread.
pub fn set_accept_shortcut(on: bool) {
    HOTKEYS.with(|h| {
        let mut guard = h.borrow_mut();
        let Some(reg) = guard.as_mut() else {
            return;
        };
        if reg.accept_on == on {
            return;
        }
        let res = if on {
            reg.manager.register(reg.accept)
        } else {
            reg.manager.unregister(reg.accept)
        };
        match res {
            Ok(()) => reg.accept_on = on,
            Err(err) => tracing::warn!(error = %err, "could not change the Tab shortcut"),
        }
    });
}
