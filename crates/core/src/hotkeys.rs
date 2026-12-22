//! Configurable global hotkey model, parsing, validation, and persistence.
//!
//! Pure domain logic with no OS calls.

use crate::settings::{SettingsError, SettingsStore};

/// Key prefix used in [`SettingsStore`] for hotkey bindings.
pub const HOTKEY_KEY_PREFIX: &str = "hotkey.";

/// Identifies a configurable global hotkey action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// Opens the popup for the selected text.
    Popup,
    /// Turns auto mode on or off.
    AutoToggle,
    /// Pauses or resumes auto mode in the active app.
    PauseApp,
    /// Undoes the last automatic fix.
    Undo,
    /// Restores the original text.
    Restore,
    /// Shows or hides the pill.
    Pill,
    /// Switches between local and API engines.
    Engine,
}

impl HotkeyAction {
    /// All configurable actions in display order.
    pub const ALL: [Self; 7] = [
        Self::Popup,
        Self::AutoToggle,
        Self::PauseApp,
        Self::Undo,
        Self::Restore,
        Self::Pill,
        Self::Engine,
    ];

    /// Stable ID used for storage (`hotkey.<id>`).
    pub fn id(self) -> &'static str {
        match self {
            Self::Popup => "popup",
            Self::AutoToggle => "auto_toggle",
            Self::PauseApp => "pause_app",
            Self::Undo => "undo",
            Self::Restore => "restore",
            Self::Pill => "pill",
            Self::Engine => "engine",
        }
    }

    /// Storage key inside [`SettingsStore`].
    pub fn storage_key(self) -> String {
        format!("{HOTKEY_KEY_PREFIX}{}", self.id())
    }

    /// Short user-facing name shown in Settings and notices.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Popup => "Popup",
            Self::AutoToggle => "Toggle auto mode",
            Self::PauseApp => "Pause in app",
            Self::Undo => "Undo fix",
            Self::Restore => "Restore original",
            Self::Pill => "Show/hide pill",
            Self::Engine => "Switch engine",
        }
    }

    /// Default binding for this action.
    pub fn default_binding(self) -> Binding {
        let key = match self {
            Self::Popup => "Space",
            Self::AutoToggle => "KeyA",
            Self::PauseApp => "KeyP",
            Self::Undo => "KeyZ",
            Self::Restore => "KeyO",
            Self::Pill => "KeyH",
            Self::Engine => "KeyE",
        };
        Binding {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: key.to_string(),
        }
    }
}

/// A physical key combination consisting of modifiers and a physical key name
/// (for example `"KeyA"`, `"Space"`, `"F9"`, `"Tab"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Binding {
    /// Control modifier.
    pub ctrl: bool,
    /// Alt modifier.
    pub alt: bool,
    /// Shift modifier.
    pub shift: bool,
    /// Windows / Super / Meta modifier.
    pub win: bool,
    /// Physical key name (matches `global_hotkey::hotkey::Code` / winit `KeyCode` Debug names).
    pub key: String,
}

impl Binding {
    /// Formats the binding in canonical stored form, e.g. `"Ctrl+Alt+KeyA"`.
    pub fn to_stored(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.win {
            parts.push("Win");
        }
        parts.push(&self.key);
        parts.join("+")
    }

    /// Parses a stored string such as `"Ctrl+Alt+KeyA"` or `"Ctrl+Alt+Space"`.
    /// Accepts `"KeyA"` or single ASCII letter `"A"` (normalized to `"KeyA"`).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut key: Option<String> = None;

        for token in trimmed.split('+') {
            let t = token.trim();
            if t.is_empty() {
                return None;
            }
            match t.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" => alt = true,
                "shift" => shift = true,
                "win" | "meta" | "super" => win = true,
                _ => {
                    if key.is_some() {
                        return None;
                    }
                    let normalized = normalize_key_name(t)?;
                    key = Some(normalized);
                }
            }
        }

        Some(Self {
            ctrl,
            alt,
            shift,
            win,
            key: key?,
        })
    }

    /// Human-friendly label, e.g. `"Ctrl+Alt+A"` or `"Ctrl+Alt+Space"`.
    pub fn display_label(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.win {
            parts.push("Win");
        }
        let key_label = display_key_name(&self.key);
        let mut out = parts.join("+");
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(key_label);
        out
    }

    /// Returns `true` if the physical key is a letter, digit, or punctuation character key.
    pub fn is_character_key(&self) -> bool {
        let k = self.key.as_str();
        if k.starts_with("Key") && k.len() == 4 {
            return true;
        }
        if k.starts_with("Digit") && k.len() == 6 {
            return true;
        }
        matches!(
            k,
            "Space"
                | "Minus"
                | "Equal"
                | "BracketLeft"
                | "BracketRight"
                | "Backslash"
                | "Semicolon"
                | "Quote"
                | "Backquote"
                | "Comma"
                | "Period"
                | "Slash"
        )
    }
}

/// Normalizes a physical key token into canonical form (e.g. `"a"` -> `"KeyA"`).
pub fn normalize_key_name(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if raw.len() == 1 {
        let ch = raw.chars().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(format!("Key{}", ch.to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Some(format!("Digit{ch}"));
        }
        return None;
    }
    if let Some(rest) = raw.strip_prefix("Key")
        && rest.len() == 1
        && rest.chars().all(|c| c.is_ascii_alphabetic())
    {
        return Some(format!("Key{}", rest.to_ascii_uppercase()));
    }
    if let Some(rest) = raw.strip_prefix("Digit")
        && rest.len() == 1
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return Some(format!("Digit{rest}"));
    }
    if let Some(rest) = raw.strip_prefix('F')
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
        && let Ok(n) = rest.parse::<u8>()
        && (1..=24).contains(&n)
    {
        return Some(format!("F{n}"));
    }
    match raw.to_ascii_lowercase().as_str() {
        "space" => Some("Space".to_string()),
        "tab" => Some("Tab".to_string()),
        "enter" => Some("Enter".to_string()),
        "escape" | "esc" => Some("Escape".to_string()),
        "backspace" => Some("Backspace".to_string()),
        "delete" | "del" => Some("Delete".to_string()),
        "insert" => Some("Insert".to_string()),
        "home" => Some("Home".to_string()),
        "end" => Some("End".to_string()),
        "pageup" => Some("PageUp".to_string()),
        "pagedown" => Some("PageDown".to_string()),
        "arrowup" | "up" => Some("ArrowUp".to_string()),
        "arrowdown" | "down" => Some("ArrowDown".to_string()),
        "arrowleft" | "left" => Some("ArrowLeft".to_string()),
        "arrowright" | "right" => Some("ArrowRight".to_string()),
        "minus" => Some("Minus".to_string()),
        "equal" => Some("Equal".to_string()),
        "bracketleft" => Some("BracketLeft".to_string()),
        "bracketright" => Some("BracketRight".to_string()),
        "backslash" => Some("Backslash".to_string()),
        "semicolon" => Some("Semicolon".to_string()),
        "quote" => Some("Quote".to_string()),
        "backquote" => Some("Backquote".to_string()),
        "comma" => Some("Comma".to_string()),
        "period" => Some("Period".to_string()),
        "slash" => Some("Slash".to_string()),
        _ => None,
    }
}

/// Converts a canonical physical key name to its UI display label.
pub fn display_key_name(key: &str) -> &str {
    if let Some(rest) = key.strip_prefix("Key") {
        return rest;
    }
    if let Some(rest) = key.strip_prefix("Digit") {
        return rest;
    }
    match key {
        "Escape" => "Esc",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        other => other,
    }
}

/// Non-blocking validation error (blocks saving/applying the binding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingError {
    /// Missing Ctrl, Alt, or Win modifier (or only Shift + character key).
    NeedsModifier,
    /// Reserved by Windows.
    ReservedByWindows,
    /// Too common a shortcut to hijack globally.
    TooCommon,
    /// Already assigned to another Handcraft action.
    AlreadyUsedBy(HotkeyAction),
}

impl BindingError {
    /// Exact user-facing error text.
    pub fn message(&self) -> String {
        match self {
            Self::NeedsModifier => "Add Ctrl, Alt or Win".to_string(),
            Self::ReservedByWindows => "Reserved by Windows".to_string(),
            Self::TooCommon => "Too common to take over".to_string(),
            Self::AlreadyUsedBy(other) => format!("Already used by {}", other.display_name()),
        }
    }
}

/// Validates `candidate` for `action` against the full binding map.
/// Returns the first failure in rule order.
pub fn validate_binding(
    action: HotkeyAction,
    candidate: &Binding,
    current: &[(HotkeyAction, Option<Binding>)],
) -> Result<(), BindingError> {
    let has_primary = candidate.ctrl || candidate.alt || candidate.win;
    if !has_primary || (!has_primary && candidate.shift && candidate.is_character_key()) {
        return Err(BindingError::NeedsModifier);
    }

    let reserved = (candidate.alt
        && !candidate.ctrl
        && !candidate.shift
        && !candidate.win
        && matches!(candidate.key.as_str(), "Tab" | "F4"))
        || (candidate.ctrl
            && candidate.shift
            && !candidate.alt
            && !candidate.win
            && candidate.key == "Escape")
        || (candidate.win
            && !candidate.ctrl
            && !candidate.alt
            && !candidate.shift
            && candidate.key == "KeyL");
    if reserved {
        return Err(BindingError::ReservedByWindows);
    }

    let too_common = candidate.ctrl
        && !candidate.alt
        && !candidate.shift
        && !candidate.win
        && matches!(
            candidate.key.as_str(),
            "KeyC"
                | "KeyV"
                | "KeyX"
                | "KeyZ"
                | "KeyY"
                | "KeyA"
                | "KeyS"
                | "KeyF"
                | "KeyP"
                | "KeyN"
                | "KeyT"
                | "KeyW"
        );
    if too_common {
        return Err(BindingError::TooCommon);
    }

    for (other, other_binding) in current {
        if *other != action && other_binding.as_ref() == Some(candidate) {
            return Err(BindingError::AlreadyUsedBy(*other));
        }
    }

    Ok(())
}

/// Returns non-blocking amber warning notes for well-known conflicts.
pub fn amber_note(binding: &Binding) -> Option<&'static str> {
    if binding.ctrl && binding.alt && !binding.shift && !binding.win {
        return match binding.key.as_str() {
            "KeyP" | "KeyO" | "KeyZ" => Some("Also used by Word"),
            "KeyE" => Some("Types € on many European keyboards"),
            _ => None,
        };
    }
    None
}

/// Returns alternative bindings in preferred order for a conflicted or taken key.
pub fn suggestions_for(action: HotkeyAction, base: &Binding) -> Vec<Binding> {
    let ctrl_shift_alt = Binding {
        ctrl: true,
        alt: true,
        shift: true,
        win: false,
        key: base.key.clone(),
    };
    let alt_shift = Binding {
        ctrl: false,
        alt: true,
        shift: true,
        win: false,
        key: base.key.clone(),
    };
    if action == HotkeyAction::Popup {
        vec![alt_shift, ctrl_shift_alt]
    } else {
        vec![ctrl_shift_alt, alt_shift]
    }
}

/// Loads all 7 hotkey bindings from [`SettingsStore`].
///
/// An empty stored value means unassigned (`None`). A missing or invalid value
/// falls back to the action's default binding.
pub fn load_bindings(store: &dyn SettingsStore) -> Vec<(HotkeyAction, Option<Binding>)> {
    HotkeyAction::ALL
        .into_iter()
        .map(|action| {
            let key = action.storage_key();
            let binding = match store.get(&key) {
                Ok(Some(raw)) if raw.trim().is_empty() => None,
                Ok(Some(raw)) => {
                    Some(Binding::parse(&raw).unwrap_or_else(|| action.default_binding()))
                }
                Ok(None) => Some(action.default_binding()),
                Err(_) => Some(action.default_binding()),
            };
            (action, binding)
        })
        .collect()
}

/// Persists a single action's binding to [`SettingsStore`].
/// Passing `None` stores an empty string (unassigned).
pub fn save_binding(
    store: &dyn SettingsStore,
    action: HotkeyAction,
    binding: Option<&Binding>,
) -> Result<(), SettingsError> {
    let value = binding.map(Binding::to_stored).unwrap_or_default();
    store.set(&action.storage_key(), &value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MemStore(Mutex<HashMap<String, String>>);

    impl MemStore {
        fn new() -> Self {
            Self(Mutex::new(HashMap::new()))
        }
    }

    impl SettingsStore for MemStore {
        fn get(&self, key: &str) -> Result<Option<String>, SettingsError> {
            Ok(self.0.lock().ok().and_then(|m| m.get(key).cloned()))
        }

        fn set(&self, key: &str, value: &str) -> Result<(), SettingsError> {
            if let Ok(mut m) = self.0.lock() {
                m.insert(key.to_string(), value.to_string());
            }
            Ok(())
        }

        fn delete(&self, key: &str) -> Result<bool, SettingsError> {
            Ok(self.0.lock().ok().and_then(|mut m| m.remove(key)).is_some())
        }
    }

    #[test]
    fn round_trip_and_display_label() {
        for action in HotkeyAction::ALL {
            let def = action.default_binding();
            let stored = def.to_stored();
            let parsed = Binding::parse(&stored);
            assert_eq!(parsed, Some(def.clone()));
            assert!(!def.display_label().is_empty());
        }
        let b = Binding::parse("Ctrl+Alt+KeyA");
        assert_eq!(
            b.as_ref().map(Binding::display_label).as_deref(),
            Some("Ctrl+Alt+A")
        );
        assert_eq!(
            Binding::parse("Ctrl+Alt+Space").map(|x| x.display_label()),
            Some("Ctrl+Alt+Space".to_string())
        );
    }

    #[test]
    fn validation_reports_every_error() {
        let all: Vec<_> = HotkeyAction::ALL
            .into_iter()
            .map(|a| (a, Some(a.default_binding())))
            .collect();

        let no_mod = Binding::parse("KeyA").expect("parse");
        assert_eq!(
            validate_binding(HotkeyAction::Undo, &no_mod, &all)
                .expect_err("should fail")
                .message(),
            "Add Ctrl, Alt or Win"
        );

        let shift_char = Binding::parse("Shift+KeyA").expect("parse");
        assert_eq!(
            validate_binding(HotkeyAction::Undo, &shift_char, &all)
                .expect_err("should fail")
                .message(),
            "Add Ctrl, Alt or Win"
        );

        for reserved in ["Alt+Tab", "Alt+F4", "Ctrl+Shift+Esc", "Win+L"] {
            let b = Binding::parse(reserved).expect("parse reserved");
            assert_eq!(
                validate_binding(HotkeyAction::Undo, &b, &all)
                    .expect_err("reserved should fail")
                    .message(),
                "Reserved by Windows"
            );
        }

        for k in ["C", "V", "X", "Z", "Y", "A", "S", "F", "P", "N", "T", "W"] {
            let b = Binding::parse(&format!("Ctrl+{k}")).expect("parse common");
            assert_eq!(
                validate_binding(HotkeyAction::Undo, &b, &all)
                    .expect_err("common should fail")
                    .message(),
                "Too common to take over"
            );
        }

        let dup = HotkeyAction::Popup.default_binding();
        assert_eq!(
            validate_binding(HotkeyAction::Undo, &dup, &all)
                .expect_err("dup should fail")
                .message(),
            "Already used by Popup"
        );
    }

    #[test]
    fn bad_stored_value_uses_default_and_empty_is_unassigned() {
        let store = MemStore::new();
        store
            .set("hotkey.popup", "not+a+real+key")
            .expect("set bad");
        store.set("hotkey.undo", "").expect("set empty");
        let loaded = load_bindings(&store);
        assert_eq!(
            loaded[0],
            (
                HotkeyAction::Popup,
                Some(HotkeyAction::Popup.default_binding())
            )
        );
        let undo = loaded
            .iter()
            .find(|(a, _)| *a == HotkeyAction::Undo)
            .expect("undo");
        assert_eq!(undo.1, None);
    }

    #[test]
    fn suggestions_put_alt_shift_first_for_popup() {
        let popup_s = suggestions_for(HotkeyAction::Popup, &HotkeyAction::Popup.default_binding());
        assert_eq!(popup_s[0].display_label(), "Alt+Shift+Space");
        assert_eq!(popup_s[1].display_label(), "Ctrl+Alt+Shift+Space");

        let undo_s = suggestions_for(HotkeyAction::Undo, &HotkeyAction::Undo.default_binding());
        assert_eq!(undo_s[0].display_label(), "Ctrl+Alt+Shift+Z");
        assert_eq!(undo_s[1].display_label(), "Alt+Shift+Z");
    }

    #[test]
    fn amber_notes_match_spec() {
        for a in [
            HotkeyAction::PauseApp,
            HotkeyAction::Restore,
            HotkeyAction::Undo,
        ] {
            assert_eq!(amber_note(&a.default_binding()), Some("Also used by Word"));
        }
        assert_eq!(
            amber_note(&HotkeyAction::Engine.default_binding()),
            Some("Types € on many European keyboards")
        );
        assert_eq!(amber_note(&HotkeyAction::Popup.default_binding()), None);
    }
}
