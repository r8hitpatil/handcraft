//! Global hotkeys: independent registration, live Valorant-style rebinding, and Tab accept.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
pub use handcraft_core::hotkeys::{
    Binding, BindingError, HotkeyAction, amber_note, load_bindings, suggestions_for,
    validate_binding,
};
use handcraft_core::settings::SettingsStore;
use slint::winit_030::winit::keyboard::KeyCode;

use crate::bootstrap::runtime::{AppCommand, BackgroundRuntime};

/// Registration state of one hotkey action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyStatus {
    /// Registered and listening.
    Active,
    /// Another application already owns this shortcut.
    InUse,
    /// Intentionally left empty by the user.
    Unassigned,
}

impl HotkeyStatus {
    /// Short status label for the Settings Hotkeys panel.
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::InUse => "In use by another app",
            Self::Unassigned => "Unassigned",
        }
    }
}

/// Snapshot of one row for the Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyRowData {
    pub action: HotkeyAction,
    pub id: &'static str,
    pub name: &'static str,
    pub binding_label: String,
    pub status: HotkeyStatus,
    pub note: String,
    pub is_amber_note: bool,
    pub is_error: bool,
    pub is_recording: bool,
    pub swap_target: Option<HotkeyAction>,
    pub swap_label: String,
    pub suggestion_1: Option<Binding>,
    pub suggestion_2: Option<Binding>,
}

/// Result of attempting to apply a binding through [`HotkeyManagerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// New binding validated and registered (or cleared).
    Applied {
        action: HotkeyAction,
        old: Option<Binding>,
        new: Option<Binding>,
    },
    /// Swapped two actions.
    Swapped {
        a: HotkeyAction,
        b: HotkeyAction,
        old_a: Option<Binding>,
        old_b: Option<Binding>,
        new_a: Option<Binding>,
        new_b: Option<Binding>,
    },
    /// Validation rejected the binding (not duplicate).
    Invalid {
        action: HotkeyAction,
        message: String,
    },
    /// Duplicate of another action; offer "Swap".
    Duplicate {
        action: HotkeyAction,
        other: HotkeyAction,
        candidate: Binding,
    },
    /// OS rejected the binding (taken by another app); old key was restored.
    InUse {
        action: HotkeyAction,
        candidate: Binding,
        suggestions: Vec<Binding>,
    },
}

/// Abstraction over OS hotkey registration so tests can fake conflicts.
pub trait HotkeyRegistrar {
    fn register(&self, key: HotKey) -> Result<(), String>;
    fn unregister(&self, key: HotKey) -> Result<(), String>;
}

impl HotkeyRegistrar for GlobalHotKeyManager {
    fn register(&self, key: HotKey) -> Result<(), String> {
        self.register(key).map_err(|err| err.to_string())
    }

    fn unregister(&self, key: HotKey) -> Result<(), String> {
        self.unregister(key).map_err(|err| err.to_string())
    }
}

/// Maps a [`HotkeyAction`] to its runtime [`AppCommand`].
pub fn command_for(action: HotkeyAction) -> AppCommand {
    match action {
        HotkeyAction::Popup => AppCommand::HotkeyPressed,
        HotkeyAction::AutoToggle => AppCommand::ToggleAuto,
        HotkeyAction::PauseApp => AppCommand::PauseCurrentApp,
        HotkeyAction::Undo => AppCommand::UndoAuto,
        HotkeyAction::Restore => AppCommand::RestoreOriginal,
        HotkeyAction::Pill => AppCommand::TogglePill,
        HotkeyAction::Engine => AppCommand::ToggleEngine,
    }
}

/// Converts a domain [`Binding`] to a `global_hotkey::HotKey`.
pub fn binding_to_hotkey(binding: &Binding) -> Option<HotKey> {
    let mut mods = Modifiers::empty();
    if binding.ctrl {
        mods |= Modifiers::CONTROL;
    }
    if binding.alt {
        mods |= Modifiers::ALT;
    }
    if binding.shift {
        mods |= Modifiers::SHIFT;
    }
    if binding.win {
        mods |= Modifiers::META;
    }
    let code = name_to_code(&binding.key)?;
    let mods_opt = if mods.is_empty() { None } else { Some(mods) };
    Some(HotKey::new(mods_opt, code))
}

fn name_to_code(name: &str) -> Option<Code> {
    Some(match name {
        "KeyA" => Code::KeyA,
        "KeyB" => Code::KeyB,
        "KeyC" => Code::KeyC,
        "KeyD" => Code::KeyD,
        "KeyE" => Code::KeyE,
        "KeyF" => Code::KeyF,
        "KeyG" => Code::KeyG,
        "KeyH" => Code::KeyH,
        "KeyI" => Code::KeyI,
        "KeyJ" => Code::KeyJ,
        "KeyK" => Code::KeyK,
        "KeyL" => Code::KeyL,
        "KeyM" => Code::KeyM,
        "KeyN" => Code::KeyN,
        "KeyO" => Code::KeyO,
        "KeyP" => Code::KeyP,
        "KeyQ" => Code::KeyQ,
        "KeyR" => Code::KeyR,
        "KeyS" => Code::KeyS,
        "KeyT" => Code::KeyT,
        "KeyU" => Code::KeyU,
        "KeyV" => Code::KeyV,
        "KeyW" => Code::KeyW,
        "KeyX" => Code::KeyX,
        "KeyY" => Code::KeyY,
        "KeyZ" => Code::KeyZ,
        "Digit0" => Code::Digit0,
        "Digit1" => Code::Digit1,
        "Digit2" => Code::Digit2,
        "Digit3" => Code::Digit3,
        "Digit4" => Code::Digit4,
        "Digit5" => Code::Digit5,
        "Digit6" => Code::Digit6,
        "Digit7" => Code::Digit7,
        "Digit8" => Code::Digit8,
        "Digit9" => Code::Digit9,
        "F1" => Code::F1,
        "F2" => Code::F2,
        "F3" => Code::F3,
        "F4" => Code::F4,
        "F5" => Code::F5,
        "F6" => Code::F6,
        "F7" => Code::F7,
        "F8" => Code::F8,
        "F9" => Code::F9,
        "F10" => Code::F10,
        "F11" => Code::F11,
        "F12" => Code::F12,
        "F13" => Code::F13,
        "F14" => Code::F14,
        "F15" => Code::F15,
        "F16" => Code::F16,
        "F17" => Code::F17,
        "F18" => Code::F18,
        "F19" => Code::F19,
        "F20" => Code::F20,
        "F21" => Code::F21,
        "F22" => Code::F22,
        "F23" => Code::F23,
        "F24" => Code::F24,
        "Space" => Code::Space,
        "Tab" => Code::Tab,
        "Enter" => Code::Enter,
        "Escape" => Code::Escape,
        "Backspace" => Code::Backspace,
        "Delete" => Code::Delete,
        "Insert" => Code::Insert,
        "Home" => Code::Home,
        "End" => Code::End,
        "PageUp" => Code::PageUp,
        "PageDown" => Code::PageDown,
        "ArrowUp" => Code::ArrowUp,
        "ArrowDown" => Code::ArrowDown,
        "ArrowLeft" => Code::ArrowLeft,
        "ArrowRight" => Code::ArrowRight,
        "Minus" => Code::Minus,
        "Equal" => Code::Equal,
        "BracketLeft" => Code::BracketLeft,
        "BracketRight" => Code::BracketRight,
        "Backslash" => Code::Backslash,
        "Semicolon" => Code::Semicolon,
        "Quote" => Code::Quote,
        "Backquote" => Code::Backquote,
        "Comma" => Code::Comma,
        "Period" => Code::Period,
        "Slash" => Code::Slash,
        _ => return None,
    })
}

/// Converts a winit physical [`KeyCode`] to our canonical key name.
pub fn physical_key_to_name(code: KeyCode) -> Option<String> {
    let s = match code {
        KeyCode::KeyA => "KeyA",
        KeyCode::KeyB => "KeyB",
        KeyCode::KeyC => "KeyC",
        KeyCode::KeyD => "KeyD",
        KeyCode::KeyE => "KeyE",
        KeyCode::KeyF => "KeyF",
        KeyCode::KeyG => "KeyG",
        KeyCode::KeyH => "KeyH",
        KeyCode::KeyI => "KeyI",
        KeyCode::KeyJ => "KeyJ",
        KeyCode::KeyK => "KeyK",
        KeyCode::KeyL => "KeyL",
        KeyCode::KeyM => "KeyM",
        KeyCode::KeyN => "KeyN",
        KeyCode::KeyO => "KeyO",
        KeyCode::KeyP => "KeyP",
        KeyCode::KeyQ => "KeyQ",
        KeyCode::KeyR => "KeyR",
        KeyCode::KeyS => "KeyS",
        KeyCode::KeyT => "KeyT",
        KeyCode::KeyU => "KeyU",
        KeyCode::KeyV => "KeyV",
        KeyCode::KeyW => "KeyW",
        KeyCode::KeyX => "KeyX",
        KeyCode::KeyY => "KeyY",
        KeyCode::KeyZ => "KeyZ",
        KeyCode::Digit0 => "Digit0",
        KeyCode::Digit1 => "Digit1",
        KeyCode::Digit2 => "Digit2",
        KeyCode::Digit3 => "Digit3",
        KeyCode::Digit4 => "Digit4",
        KeyCode::Digit5 => "Digit5",
        KeyCode::Digit6 => "Digit6",
        KeyCode::Digit7 => "Digit7",
        KeyCode::Digit8 => "Digit8",
        KeyCode::Digit9 => "Digit9",
        KeyCode::F1 => "F1",
        KeyCode::F2 => "F2",
        KeyCode::F3 => "F3",
        KeyCode::F4 => "F4",
        KeyCode::F5 => "F5",
        KeyCode::F6 => "F6",
        KeyCode::F7 => "F7",
        KeyCode::F8 => "F8",
        KeyCode::F9 => "F9",
        KeyCode::F10 => "F10",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::F13 => "F13",
        KeyCode::F14 => "F14",
        KeyCode::F15 => "F15",
        KeyCode::F16 => "F16",
        KeyCode::F17 => "F17",
        KeyCode::F18 => "F18",
        KeyCode::F19 => "F19",
        KeyCode::F20 => "F20",
        KeyCode::F21 => "F21",
        KeyCode::F22 => "F22",
        KeyCode::F23 => "F23",
        KeyCode::F24 => "F24",
        KeyCode::Space => "Space",
        KeyCode::Tab => "Tab",
        KeyCode::Enter => "Enter",
        KeyCode::Escape => "Escape",
        KeyCode::Backspace => "Backspace",
        KeyCode::Delete => "Delete",
        KeyCode::Insert => "Insert",
        KeyCode::Home => "Home",
        KeyCode::End => "End",
        KeyCode::PageUp => "PageUp",
        KeyCode::PageDown => "PageDown",
        KeyCode::ArrowUp => "ArrowUp",
        KeyCode::ArrowDown => "ArrowDown",
        KeyCode::ArrowLeft => "ArrowLeft",
        KeyCode::ArrowRight => "ArrowRight",
        KeyCode::Minus => "Minus",
        KeyCode::Equal => "Equal",
        KeyCode::BracketLeft => "BracketLeft",
        KeyCode::BracketRight => "BracketRight",
        KeyCode::Backslash => "Backslash",
        KeyCode::Semicolon => "Semicolon",
        KeyCode::Quote => "Quote",
        KeyCode::Backquote => "Backquote",
        KeyCode::Comma => "Comma",
        KeyCode::Period => "Period",
        KeyCode::Slash => "Slash",
        _ => return None,
    };
    Some(s.to_string())
}

/// Returns `true` if `code` is a standalone modifier key.
pub fn is_modifier_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::SuperLeft
            | KeyCode::SuperRight
    )
}

/// Formats live held modifiers for the `"Press keys…"` prompt.
pub fn format_recording_prompt(ctrl: bool, alt: bool, shift: bool, win: bool) -> String {
    let mut parts = Vec::with_capacity(4);
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    if parts.is_empty() {
        "Press keys…".to_string()
    } else {
        format!("Press keys… {}", parts.join("+"))
    }
}

/// Per-row feedback cleared when starting a new edit or applying a valid key.
#[derive(Debug, Clone, Default)]
struct RowFeedback {
    error: Option<String>,
    swap_target: Option<(HotkeyAction, Binding)>,
    suggestions: Vec<Binding>,
}

/// Pure, testable state machine managing all 7 configurable hotkeys.
pub struct HotkeyManagerState {
    pub bindings: Vec<(HotkeyAction, Option<Binding>)>,
    pub statuses: Vec<HotkeyStatus>,
    id_map: Arc<Mutex<Vec<(u32, HotkeyAction)>>>,
    registered_keys: Vec<HotKey>,
    pub recording: Option<HotkeyAction>,
    pub held_mods: (bool, bool, bool, bool),
    feedback: Vec<RowFeedback>,
}

impl HotkeyManagerState {
    /// Creates a new state from `bindings` (one per [`HotkeyAction`]).
    pub fn new(
        bindings: Vec<(HotkeyAction, Option<Binding>)>,
        id_map: Arc<Mutex<Vec<(u32, HotkeyAction)>>>,
    ) -> Self {
        let len = bindings.len();
        Self {
            bindings,
            statuses: vec![HotkeyStatus::Unassigned; len],
            id_map,
            registered_keys: Vec::new(),
            recording: None,
            held_mods: (false, false, false, false),
            feedback: vec![RowFeedback::default(); len],
        }
    }

    fn index_of(&self, action: HotkeyAction) -> Option<usize> {
        self.bindings.iter().position(|(a, _)| *a == action)
    }

    /// Returns the current display label for `action`, or `""` if unassigned.
    pub fn label_for(&self, action: HotkeyAction) -> String {
        self.index_of(action)
            .and_then(|i| self.bindings[i].1.as_ref())
            .map(Binding::display_label)
            .unwrap_or_default()
    }

    /// Unregisters every currently registered hotkey.
    pub fn unregister_all(&mut self, registrar: &dyn HotkeyRegistrar) {
        for key in self.registered_keys.drain(..) {
            // Intentionally ignore: best-effort cleanup before re-registering.
            let _ = registrar.unregister(key);
        }
        if let Ok(mut map) = self.id_map.lock() {
            map.clear();
        }
    }

    /// Registers every configured binding independently, updating statuses and `id_map`.
    pub fn restore_all(&mut self, registrar: &dyn HotkeyRegistrar) {
        self.unregister_all(registrar);
        let mut new_map = Vec::with_capacity(self.bindings.len());
        for (i, (action, binding_opt)) in self.bindings.iter().enumerate() {
            let Some(binding) = binding_opt else {
                self.statuses[i] = HotkeyStatus::Unassigned;
                continue;
            };
            let Some(hk) = binding_to_hotkey(binding) else {
                self.statuses[i] = HotkeyStatus::InUse;
                continue;
            };
            match registrar.register(hk) {
                Ok(()) => {
                    self.registered_keys.push(hk);
                    new_map.push((hk.id(), *action));
                    self.statuses[i] = HotkeyStatus::Active;
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        action = action.display_name(),
                        hotkey = %binding.display_label(),
                        "hotkey unavailable"
                    );
                    self.statuses[i] = HotkeyStatus::InUse;
                }
            }
        }
        if let Ok(mut map) = self.id_map.lock() {
            *map = new_map;
        }
    }

    /// Begins recording for `action` by unregistering all our keys.
    pub fn begin_recording(&mut self, action: HotkeyAction, registrar: &dyn HotkeyRegistrar) {
        if let Some(i) = self.index_of(action) {
            self.feedback[i] = RowFeedback::default();
        }
        self.recording = Some(action);
        self.held_mods = (false, false, false, false);
        self.unregister_all(registrar);
    }

    /// Cancels recording (if any) and restores all keys.
    pub fn cancel_recording(
        &mut self,
        registrar: &dyn HotkeyRegistrar,
        reason: Option<String>,
    ) -> bool {
        let Some(action) = self.recording.take() else {
            return false;
        };
        self.held_mods = (false, false, false, false);
        if let (Some(msg), Some(i)) = (reason, self.index_of(action)) {
            self.feedback[i] = RowFeedback {
                error: Some(msg),
                swap_target: None,
                suggestions: Vec::new(),
            };
        }
        self.restore_all(registrar);
        true
    }

    /// Tests candidate suggestions and returns up to 2 that pass a test registration
    /// and do not collide with any other action.
    fn working_suggestions(
        &self,
        action: HotkeyAction,
        base: &Binding,
        registrar: &dyn HotkeyRegistrar,
    ) -> Vec<Binding> {
        let mut out = Vec::new();
        for cand in suggestions_for(action, base) {
            if out.len() >= 2 {
                break;
            }
            if validate_binding(action, &cand, &self.bindings).is_err() {
                continue;
            }
            let Some(hk) = binding_to_hotkey(&cand) else {
                continue;
            };
            if registrar.register(hk).is_ok() {
                // Intentionally ignore: immediately release the test probe.
                let _ = registrar.unregister(hk);
                out.push(cand);
            }
        }
        out
    }

    /// Validates and applies `candidate` for `action`, restoring all other keys on every path.
    pub fn apply_binding(
        &mut self,
        action: HotkeyAction,
        candidate: Option<Binding>,
        registrar: &dyn HotkeyRegistrar,
    ) -> ApplyOutcome {
        self.recording = None;
        self.held_mods = (false, false, false, false);
        self.unregister_all(registrar);

        let Some(idx) = self.index_of(action) else {
            self.restore_all(registrar);
            return ApplyOutcome::Invalid {
                action,
                message: "Unknown action".to_string(),
            };
        };
        let old = self.bindings[idx].1.clone();

        let Some(cand) = candidate else {
            self.bindings[idx].1 = None;
            self.feedback[idx] = RowFeedback::default();
            self.restore_all(registrar);
            return ApplyOutcome::Applied {
                action,
                old,
                new: None,
            };
        };

        if let Err(err) = validate_binding(action, &cand, &self.bindings) {
            return match err {
                BindingError::AlreadyUsedBy(other) => {
                    self.feedback[idx] = RowFeedback {
                        error: Some(err.message()),
                        swap_target: Some((other, cand.clone())),
                        suggestions: Vec::new(),
                    };
                    self.restore_all(registrar);
                    ApplyOutcome::Duplicate {
                        action,
                        other,
                        candidate: cand,
                    }
                }
                other => {
                    let msg = other.message();
                    self.feedback[idx] = RowFeedback {
                        error: Some(msg.clone()),
                        swap_target: None,
                        suggestions: Vec::new(),
                    };
                    self.restore_all(registrar);
                    ApplyOutcome::Invalid {
                        action,
                        message: msg,
                    }
                }
            };
        }

        // Same as current: keep cleanly.
        if old.as_ref() == Some(&cand) {
            self.feedback[idx] = RowFeedback::default();
            self.restore_all(registrar);
            return ApplyOutcome::Applied {
                action,
                old,
                new: Some(cand),
            };
        }

        let Some(hk) = binding_to_hotkey(&cand) else {
            let msg = "Unsupported key".to_string();
            self.feedback[idx] = RowFeedback {
                error: Some(msg.clone()),
                swap_target: None,
                suggestions: Vec::new(),
            };
            self.restore_all(registrar);
            return ApplyOutcome::Invalid {
                action,
                message: msg,
            };
        };

        // Try registering the new key first.
        match registrar.register(hk) {
            Ok(()) => {
                // Release before restore_all registers every key consistently.
                let _ = registrar.unregister(hk);
                self.bindings[idx].1 = Some(cand.clone());
                self.feedback[idx] = RowFeedback::default();
                self.restore_all(registrar);
                ApplyOutcome::Applied {
                    action,
                    old,
                    new: Some(cand),
                }
            }
            Err(_) => {
                let suggestions = self.working_suggestions(action, &cand, registrar);
                self.feedback[idx] = RowFeedback {
                    error: Some("In use by another app".to_string()),
                    swap_target: None,
                    suggestions: suggestions.clone(),
                };
                self.restore_all(registrar);
                ApplyOutcome::InUse {
                    action,
                    candidate: cand,
                    suggestions,
                }
            }
        }
    }

    /// Swaps bindings of `a` and `b`.
    pub fn swap_bindings(
        &mut self,
        a: HotkeyAction,
        b: HotkeyAction,
        registrar: &dyn HotkeyRegistrar,
    ) -> ApplyOutcome {
        self.unregister_all(registrar);
        let (Some(ia), Some(ib)) = (self.index_of(a), self.index_of(b)) else {
            self.restore_all(registrar);
            return ApplyOutcome::Invalid {
                action: a,
                message: "Unknown action".to_string(),
            };
        };
        let old_a = self.bindings[ia].1.clone();
        let old_b = self.bindings[ib].1.clone();
        self.bindings[ia].1 = old_b.clone();
        self.bindings[ib].1 = old_a.clone();
        self.feedback[ia] = RowFeedback::default();
        self.feedback[ib] = RowFeedback::default();
        self.restore_all(registrar);
        ApplyOutcome::Swapped {
            a,
            b,
            old_a: old_a.clone(),
            old_b: old_b.clone(),
            new_a: old_b,
            new_b: old_a,
        }
    }

    /// Resets every action to its default binding; returns the previous bindings for rollback.
    pub fn reset_all(
        &mut self,
        registrar: &dyn HotkeyRegistrar,
    ) -> Vec<(HotkeyAction, Option<Binding>)> {
        self.recording = None;
        self.unregister_all(registrar);
        let old = self.bindings.clone();
        for (i, (action, binding)) in self.bindings.iter_mut().enumerate() {
            *binding = Some(action.default_binding());
            self.feedback[i] = RowFeedback::default();
        }
        self.restore_all(registrar);
        old
    }

    /// Rolls back a single action after a failed background save.
    pub fn rollback(
        &mut self,
        action: HotkeyAction,
        old: Option<Binding>,
        registrar: &dyn HotkeyRegistrar,
    ) {
        self.unregister_all(registrar);
        if let Some(i) = self.index_of(action) {
            self.bindings[i].1 = old;
            self.feedback[i].error = Some("Failed to save shortcut; reverted".to_string());
        }
        self.restore_all(registrar);
    }

    /// Rolls back a swap after a failed background save.
    pub fn rollback_swap(
        &mut self,
        a: HotkeyAction,
        b: HotkeyAction,
        old_a: Option<Binding>,
        old_b: Option<Binding>,
        registrar: &dyn HotkeyRegistrar,
    ) {
        self.unregister_all(registrar);
        if let Some(ia) = self.index_of(a) {
            self.bindings[ia].1 = old_a;
            self.feedback[ia].error = Some("Failed to save shortcut; reverted".to_string());
        }
        if let Some(ib) = self.index_of(b) {
            self.bindings[ib].1 = old_b;
        }
        self.restore_all(registrar);
    }

    /// Rolls back a reset-all after a failed background save.
    pub fn rollback_all(
        &mut self,
        old: Vec<(HotkeyAction, Option<Binding>)>,
        registrar: &dyn HotkeyRegistrar,
    ) {
        self.unregister_all(registrar);
        self.bindings = old;
        self.restore_all(registrar);
    }

    /// Builds UI row snapshots for Settings.
    pub fn rows(&self) -> Vec<HotkeyRowData> {
        self.bindings
            .iter()
            .enumerate()
            .map(|(i, (action, binding_opt))| {
                let is_rec = self.recording == Some(*action);
                let fb = &self.feedback[i];
                let binding_label = if is_rec {
                    format_recording_prompt(
                        self.held_mods.0,
                        self.held_mods.1,
                        self.held_mods.2,
                        self.held_mods.3,
                    )
                } else {
                    binding_opt
                        .as_ref()
                        .map(Binding::display_label)
                        .unwrap_or_else(|| "Unassigned".to_string())
                };
                let (note, is_amber, is_error) = if let Some(err) = &fb.error {
                    (err.clone(), false, true)
                } else if self.statuses[i] == HotkeyStatus::InUse {
                    (HotkeyStatus::InUse.label().to_string(), false, true)
                } else if let Some(amber) = binding_opt.as_ref().and_then(amber_note) {
                    (amber.to_string(), true, false)
                } else {
                    (String::new(), false, false)
                };
                let (swap_target, swap_label) = match &fb.swap_target {
                    Some((other, _)) => {
                        (Some(*other), format!("Swap with {}", other.display_name()))
                    }
                    None => (None, String::new()),
                };
                HotkeyRowData {
                    action: *action,
                    id: action.id(),
                    name: action.display_name(),
                    binding_label,
                    status: self.statuses[i],
                    note,
                    is_amber_note: is_amber,
                    is_error,
                    is_recording: is_rec,
                    swap_target,
                    swap_label,
                    suggestion_1: fb.suggestions.first().cloned(),
                    suggestion_2: fb.suggestions.get(1).cloned(),
                }
            })
            .collect()
    }

    /// Pill notice naming failed actions and keys, if any.
    pub fn failed_notice(&self) -> Option<String> {
        let failed: Vec<String> = self
            .bindings
            .iter()
            .zip(self.statuses.iter())
            .filter_map(|((action, binding), status)| {
                if *status == HotkeyStatus::InUse {
                    let key = binding
                        .as_ref()
                        .map(Binding::display_label)
                        .unwrap_or_default();
                    Some(format!("{} ({key})", action.display_name()))
                } else {
                    None
                }
            })
            .collect();
        if failed.is_empty() {
            None
        } else {
            Some(format!("Shortcut in use: {}", failed.join(", ")))
        }
    }

    /// Tray status naming only failed keys, if any.
    pub fn failed_tray_status(&self) -> Option<String> {
        let failed: Vec<String> = self
            .bindings
            .iter()
            .zip(self.statuses.iter())
            .filter_map(|((_, binding), status)| {
                if *status == HotkeyStatus::InUse {
                    binding.as_ref().map(Binding::display_label)
                } else {
                    None
                }
            })
            .collect();
        if failed.is_empty() {
            None
        } else {
            Some(format!("Hotkey in use: {}", failed.join(", ")))
        }
    }

    /// Returns `true` if at least one action is actively registered.
    pub fn any_active(&self) -> bool {
        self.statuses.contains(&HotkeyStatus::Active)
    }
}

struct Registered {
    manager: GlobalHotKeyManager,
    state: HotkeyManagerState,
    accept: HotKey,
    accept_on: bool,
}

thread_local! {
    static HOTKEYS: RefCell<Option<Registered>> = const { RefCell::new(None) };
}

/// Keeps the registered hotkeys alive for the lifetime of the GUI event loop.
pub struct HotkeyHandle {
    pub any_active: bool,
    pub failed_notice: Option<String>,
    pub failed_tray_status: Option<String>,
}

impl HotkeyHandle {
    pub fn any_active(&self) -> bool {
        self.any_active
    }

    pub fn failed_notice(&self) -> Option<String> {
        self.failed_notice.clone()
    }

    pub fn failed_tray_status(&self) -> Option<String> {
        self.failed_tray_status.clone()
    }
}

/// Registers persisted hotkeys on the main thread and forwards presses to `rt`.
pub fn register_global_hotkey(
    rt: &BackgroundRuntime,
    store: &dyn SettingsStore,
) -> Result<HotkeyHandle, String> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|err| format!("Failed to initialize hotkey manager: {err}"))?;

    let bindings = load_bindings(store);
    let id_map = Arc::new(Mutex::new(Vec::new()));
    let mut state = HotkeyManagerState::new(bindings, Arc::clone(&id_map));
    state.restore_all(&manager);

    let accept = HotKey::new(None, Code::Tab);
    let accept_id = accept.id();
    let sender = rt.sender();

    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state != HotKeyState::Pressed {
            return;
        }
        let cmd = if event.id == accept_id {
            AppCommand::AcceptSuggestion
        } else {
            let found = id_map
                .lock()
                .ok()
                .and_then(|m| m.iter().find(|(id, _)| *id == event.id).map(|(_, a)| *a));
            match found {
                Some(action) => command_for(action),
                None => return,
            }
        };
        // Intentionally ignore: channel only closes during shutdown.
        let _ = sender.send(cmd);
    }));

    let handle = HotkeyHandle {
        any_active: state.any_active(),
        failed_notice: state.failed_notice(),
        failed_tray_status: state.failed_tray_status(),
    };

    HOTKEYS.with(|h| {
        *h.borrow_mut() = Some(Registered {
            manager,
            state,
            accept,
            accept_on: false,
        });
    });
    Ok(handle)
}

fn with_reg<R>(f: impl FnOnce(&mut Registered) -> R) -> Option<R> {
    HOTKEYS.with(|h| h.borrow_mut().as_mut().map(f))
}

/// Returns `true` when currently capturing a new hotkey binding.
pub fn is_recording() -> bool {
    HOTKEYS.with(|h| {
        h.borrow()
            .as_ref()
            .is_some_and(|r| r.state.recording.is_some())
    })
}

/// Starts recording for `action` (unregisters all our hotkeys).
pub fn begin_recording(action: HotkeyAction) {
    with_reg(|r| r.state.begin_recording(action, &r.manager));
}

/// Cancels recording if active, restoring all hotkeys.
pub fn cancel_recording(reason: Option<String>) -> bool {
    with_reg(|r| r.state.cancel_recording(&r.manager, reason)).unwrap_or(false)
}

/// Updates live held modifiers during recording.
pub fn update_held_modifiers(ctrl: bool, alt: bool, shift: bool, win: bool) {
    with_reg(|r| {
        if r.state.recording.is_some() {
            r.state.held_mods = (ctrl, alt, shift, win);
        }
    });
}

/// Returns currently held modifiers during recording.
pub fn held_modifiers() -> (bool, bool, bool, bool) {
    HOTKEYS.with(|h| {
        h.borrow()
            .as_ref()
            .map(|r| r.state.held_mods)
            .unwrap_or((false, false, false, false))
    })
}

/// Finishes recording with `candidate` for the currently recording action.
pub fn finish_recording(candidate: Binding) -> Option<ApplyOutcome> {
    with_reg(|r| {
        let action = r.state.recording?;
        Some(r.state.apply_binding(action, Some(candidate), &r.manager))
    })
    .flatten()
}

/// Applies a binding (used for Clear, Reset, and suggestion clicks).
pub fn apply_binding(action: HotkeyAction, candidate: Option<Binding>) -> Option<ApplyOutcome> {
    with_reg(|r| r.state.apply_binding(action, candidate, &r.manager))
}

/// Swaps `a` with `b`.
pub fn swap_bindings(a: HotkeyAction, b: HotkeyAction) -> Option<ApplyOutcome> {
    with_reg(|r| r.state.swap_bindings(a, b, &r.manager))
}

/// Snapshot of all hotkey bindings.
pub type BindingList = Vec<(HotkeyAction, Option<Binding>)>;

/// Resets all hotkeys to defaults; returns `(new, old)` snapshots for rollback.
pub fn reset_all_hotkeys() -> Option<(BindingList, BindingList)> {
    with_reg(|r| {
        let old = r.state.reset_all(&r.manager);
        let new = r.state.bindings.clone();
        (new, old)
    })
}

/// Rolls back a single action after a failed DB write.
pub fn rollback_binding(action: HotkeyAction, old: Option<Binding>) {
    with_reg(|r| r.state.rollback(action, old, &r.manager));
}

/// Rolls back a swap after a failed DB write.
pub fn rollback_swap(
    a: HotkeyAction,
    b: HotkeyAction,
    old_a: Option<Binding>,
    old_b: Option<Binding>,
) {
    with_reg(|r| r.state.rollback_swap(a, b, old_a, old_b, &r.manager));
}

/// Rolls back reset-all after a failed DB write.
pub fn rollback_all(old: Vec<(HotkeyAction, Option<Binding>)>) {
    with_reg(|r| r.state.rollback_all(old, &r.manager));
}

/// Snapshots UI rows for the Settings Hotkeys panel.
pub fn snapshot_rows() -> Vec<HotkeyRowData> {
    HOTKEYS.with(|h| {
        h.borrow()
            .as_ref()
            .map(|r| r.state.rows())
            .unwrap_or_default()
    })
}

/// Returns the live label for `action`.
pub fn live_label(action: HotkeyAction) -> String {
    HOTKEYS.with(|h| {
        h.borrow()
            .as_ref()
            .map(|r| r.state.label_for(action))
            .unwrap_or_else(|| action.default_binding().display_label())
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    struct FakeRegistrar {
        taken: HashSet<u32>,
        registered: RefCell<HashSet<u32>>,
    }

    impl FakeRegistrar {
        fn new(taken: impl IntoIterator<Item = u32>) -> Self {
            Self {
                taken: taken.into_iter().collect(),
                registered: RefCell::new(HashSet::new()),
            }
        }

        fn is_registered(&self, b: &Binding) -> bool {
            let Some(hk) = binding_to_hotkey(b) else {
                return false;
            };
            self.registered.borrow().contains(&hk.id())
        }
    }

    impl HotkeyRegistrar for FakeRegistrar {
        fn register(&self, key: HotKey) -> Result<(), String> {
            if self.taken.contains(&key.id()) {
                Err("already registered".to_string())
            } else {
                self.registered.borrow_mut().insert(key.id());
                Ok(())
            }
        }

        fn unregister(&self, key: HotKey) -> Result<(), String> {
            self.registered.borrow_mut().remove(&key.id());
            Ok(())
        }
    }

    fn default_bindings() -> Vec<(HotkeyAction, Option<Binding>)> {
        HotkeyAction::ALL
            .into_iter()
            .map(|a| (a, Some(a.default_binding())))
            .collect()
    }

    #[test]
    fn popup_taken_leaves_other_six_active() {
        let popup_id = binding_to_hotkey(&HotkeyAction::Popup.default_binding())
            .expect("popup hotkey")
            .id();
        let fake = FakeRegistrar::new([popup_id]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        assert_eq!(st.statuses[0], HotkeyStatus::InUse);
        for status in &st.statuses[1..] {
            assert_eq!(*status, HotkeyStatus::Active);
        }
        assert_eq!(
            st.failed_notice().as_deref(),
            Some("Shortcut in use: Popup (Ctrl+Alt+Space)")
        );
        assert_eq!(
            st.failed_tray_status().as_deref(),
            Some("Hotkey in use: Ctrl+Alt+Space")
        );
    }

    #[test]
    fn rebind_registers_new_key_and_updates_status() {
        let fake = FakeRegistrar::new([]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        let new_b = Binding::parse("Ctrl+Alt+KeyK").expect("parse");
        let outcome = st.apply_binding(HotkeyAction::Undo, Some(new_b.clone()), &fake);
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        assert!(fake.is_registered(&new_b));
        assert!(!fake.is_registered(&HotkeyAction::Undo.default_binding()));
        assert_eq!(st.label_for(HotkeyAction::Undo), "Ctrl+Alt+K");
    }

    #[test]
    fn taken_key_keeps_old_binding_and_offers_suggestions() {
        let taken_b = Binding::parse("Ctrl+Alt+KeyK").expect("parse");
        let taken_id = binding_to_hotkey(&taken_b).expect("hk").id();
        let fake = FakeRegistrar::new([taken_id]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        let outcome = st.apply_binding(HotkeyAction::Undo, Some(taken_b), &fake);
        match outcome {
            ApplyOutcome::InUse { suggestions, .. } => {
                assert_eq!(suggestions.len(), 2);
                assert_eq!(suggestions[0].display_label(), "Ctrl+Alt+Shift+K");
            }
            other => panic!("expected InUse, got {other:?}"),
        }
        let old = HotkeyAction::Undo.default_binding();
        assert_eq!(st.label_for(HotkeyAction::Undo), old.display_label());
        assert!(fake.is_registered(&old));
    }

    #[test]
    fn swap_exchanges_two_actions_and_restores_all() {
        let fake = FakeRegistrar::new([]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        let popup_old = HotkeyAction::Popup.default_binding();
        let undo_old = HotkeyAction::Undo.default_binding();

        let dup = st.apply_binding(HotkeyAction::Undo, Some(popup_old.clone()), &fake);
        assert!(matches!(
            dup,
            ApplyOutcome::Duplicate {
                other: HotkeyAction::Popup,
                ..
            }
        ));

        let swapped = st.swap_bindings(HotkeyAction::Undo, HotkeyAction::Popup, &fake);
        assert!(matches!(swapped, ApplyOutcome::Swapped { .. }));
        assert_eq!(st.label_for(HotkeyAction::Undo), popup_old.display_label());
        assert_eq!(st.label_for(HotkeyAction::Popup), undo_old.display_label());
        assert!(fake.is_registered(&popup_old));
        assert!(fake.is_registered(&undo_old));
    }

    #[test]
    fn cancel_restores_all_registered_keys() {
        let fake = FakeRegistrar::new([]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        st.begin_recording(HotkeyAction::Popup, &fake);
        assert!(fake.registered.borrow().is_empty());

        let cancelled = st.cancel_recording(
            &fake,
            Some("Nothing recorded. That shortcut may belong to another app.".to_string()),
        );
        assert!(cancelled);
        assert_eq!(fake.registered.borrow().len(), 7);
        assert!(st.rows()[0].note.contains("Nothing recorded"));
    }

    #[test]
    fn failed_save_rollback_restores_old_key() {
        let fake = FakeRegistrar::new([]);
        let mut st = HotkeyManagerState::new(default_bindings(), Arc::new(Mutex::new(Vec::new())));
        st.restore_all(&fake);

        let old = HotkeyAction::Undo.default_binding();
        let new_b = Binding::parse("Ctrl+Alt+KeyK").expect("parse");
        let _ = st.apply_binding(HotkeyAction::Undo, Some(new_b.clone()), &fake);
        assert!(fake.is_registered(&new_b));

        st.rollback(HotkeyAction::Undo, Some(old.clone()), &fake);
        assert!(fake.is_registered(&old));
        assert!(!fake.is_registered(&new_b));
        assert_eq!(st.label_for(HotkeyAction::Undo), old.display_label());
    }
}
