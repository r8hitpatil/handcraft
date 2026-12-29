//! Small user preferences (auto mode, sound, pill, accent), stored in the settings table.

use std::sync::Arc;

use crate::autofix::{
    AppRules, DEFAULT_API_CHECKS_PER_HOUR, MAX_API_CHECKS_PER_HOUR, MIN_API_CHECKS_PER_HOUR,
};
use crate::settings::{SettingsError, SettingsStore};

const K_AUTO: &str = "auto.enabled";
const K_AUTO_PAUSE_MS: &str = "auto.pause_ms";
const K_UNDERLINE_SPELLING: &str = "auto.underline_spelling";
const K_TYPING_ANIM_ENABLED: &str = "feedback.typing_anim_enabled";
const K_TYPING_STYLE: &str = "feedback.typing_style";
const K_TYPING_OPACITY: &str = "feedback.typing_opacity";
const K_LOADING_STYLE: &str = "feedback.loading_style";
const K_LOADING_OPACITY: &str = "feedback.loading_opacity";
const K_PREVIEW_CHANGES: &str = "feedback.preview_changes";
const K_PREVIEW_MS: &str = "feedback.preview_ms";
const K_API_OPT_IN: &str = "auto.api_opt_in";
const K_API_MODE: &str = "auto.api_mode";
const K_API_CHECKS_PER_HOUR: &str = "auto.api_checks_per_hour";
const K_API_ALL: &str = "auto.api_all_apps";
const K_API_ALLOWED: &str = "auto.api_allowed";
const K_BLOCKED: &str = "auto.blocked";
const K_SOUND: &str = "sound.enabled";
const K_VOLUME: &str = "sound.volume";
const K_UI_SOUNDS: &str = "sound.ui_clicks";
const K_HOVER_SOUNDS: &str = "sound.ui_hover";
const K_SETUP_DONE_VERSION: &str = "setup.done_version";
const K_PILL_HIDDEN: &str = "pill.hidden";
const K_ACCENT: &str = "pill.accent";
const K_GLASS: &str = "pill.glass";
const K_STORAGE_AUTO_CLEAN: &str = "storage.auto_clean";
const K_STORAGE_LIMIT_MB: &str = "storage.limit_mb";
const K_CLEAN_ONLY_MARKED: &str = "storage.clean_only_marked";
const K_HISTORY_MAX_DAYS: &str = "storage.history_max_days";
const K_USE_GPU: &str = "inference.use_gpu";
const K_POS_PREFIX: &str = "pill.pos.";

/// Policy mode for cloud auto-mode checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApiMode {
    /// Send every dirty complete unit to the cloud engine (default).
    #[default]
    Smart,
    /// Only call the cloud engine when Tier-0 local checks find an issue.
    Economy,
}

impl ApiMode {
    /// Stable settings value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smart => "smart",
            Self::Economy => "economy",
        }
    }

    /// Parses a settings value, defaulting to [`ApiMode::Smart`].
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("economy") => Self::Economy,
            _ => Self::Smart,
        }
    }
}

/// Default sound volume on a 0-100 scale.
pub const DEFAULT_VOLUME: u8 = 50;

/// Default auto-fix pause duration in milliseconds.
pub const DEFAULT_AUTO_PAUSE_MS: u32 = 5_000;

/// Accent colour preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Accent {
    /// Cyber cyan to neon magenta (default).
    #[default]
    Cyber,
    /// Synthwave violet to pink.
    Synthwave,
    /// Matrix lime to cyan.
    Matrix,
    /// Solar amber to neon red.
    Solar,
    /// Lavender to mint.
    LavenderMint,
    /// Peach to lavender.
    Dusk,
    /// Mint to sky.
    Sage,
}

impl Accent {
    /// Every preset in the order shown in settings.
    pub const ALL: [Accent; 7] = [
        Self::Cyber,
        Self::Synthwave,
        Self::Matrix,
        Self::Solar,
        Self::LavenderMint,
        Self::Dusk,
        Self::Sage,
    ];

    /// Stable id.
    pub fn id(self) -> &'static str {
        match self {
            Self::Cyber => "cyber",
            Self::Synthwave => "synthwave",
            Self::Matrix => "matrix",
            Self::Solar => "solar",
            Self::LavenderMint => "lavender-mint",
            Self::Dusk => "dusk",
            Self::Sage => "sage",
        }
    }

    /// Parses a stable id, defaulting to the first preset.
    pub fn parse(value: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|a| Some(a.id()) == value)
            .unwrap_or_default()
    }

    /// Display name.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Cyber => "Cyber",
            Self::Synthwave => "Synthwave",
            Self::Matrix => "Matrix",
            Self::Solar => "Solar",
            Self::LavenderMint => "Lavender mint",
            Self::Dusk => "Dusk",
            Self::Sage => "Sage",
        }
    }

    /// Gradient start and end as `0xRRGGBB`.
    pub fn stops(self) -> (u32, u32) {
        match self {
            Self::Cyber => (0x22D3EE, 0xF472B6),
            Self::Synthwave => (0xA78BFA, 0xF472B6),
            Self::Matrix => (0xA3E635, 0x22D3EE),
            Self::Solar => (0xFBBF24, 0xFB7185),
            Self::LavenderMint => (0xB9A7FF, 0x8FF0D0),
            Self::Dusk => (0xFFC7A8, 0xB9A7FF),
            Self::Sage => (0x8FF0D0, 0x8CC8FF),
        }
    }
}

/// All preferences with defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// Auto mode on or off.
    pub auto_enabled: bool,
    /// Quiet time (ms) before auto mode checks the text box (1500-10000).
    pub auto_pause_ms: u32,
    /// Show local red underlines for misspelled words.
    pub underline_spelling: bool,
    /// Show animated indicator while typing.
    pub typing_anim_enabled: bool,
    /// Selected typing animation style index (0..=11).
    pub typing_style: u8,
    /// Typing animation opacity percent (10..=100).
    pub typing_opacity: u8,
    /// Selected loading animation style index (0..=11).
    pub loading_style: u8,
    /// Loading animation opacity percent (30..=100).
    pub loading_opacity: u8,
    /// Preview changed words before applying an auto-fix.
    pub preview_changes: bool,
    /// Preview duration in milliseconds (0..=1500).
    pub preview_ms: u16,
    /// The person agreed that auto mode may send sentences to their API provider.
    pub api_auto_opt_in: bool,
    /// Cloud auto-mode check policy (`Smart` or `Economy`).
    pub api_mode: ApiMode,
    /// Rolling-hour cap on automatic cloud checks (20..=600).
    pub api_checks_per_hour: u16,
    /// Per-app rules.
    pub rules: AppRules,
    /// Play sounds.
    pub sound_enabled: bool,
    /// Play soft UI click/tab/toggle sounds.
    pub ui_sounds: bool,
    /// Play ultra-quiet hover ticks.
    pub hover_sounds: bool,
    /// Volume 0-100.
    pub sound_volume: u8,
    /// Hide the pill completely.
    pub pill_hidden: bool,
    /// Accent preset.
    pub accent: Accent,
    /// Use the glass material when the OS supports it.
    pub glass: bool,
    /// Automatically delete cache/history when over the combined limit.
    pub storage_auto_clean: bool,
    /// Combined cache + history limit in megabytes (20..=50).
    pub storage_limit_mb: u8,
    /// When over limit, delete only marked items.
    pub clean_only_marked: bool,
    /// Delete history older than this many days (`0` = never).
    pub history_max_days: u16,
    /// Run the local model on the GPU (NVIDIA CUDA worker build) when available.
    pub use_gpu: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            auto_enabled: true,
            auto_pause_ms: DEFAULT_AUTO_PAUSE_MS,
            underline_spelling: true,
            typing_anim_enabled: true,
            typing_style: 0,
            typing_opacity: 70,
            loading_style: 0,
            loading_opacity: 100,
            preview_changes: true,
            preview_ms: 400,
            api_auto_opt_in: false,
            api_mode: ApiMode::default(),
            api_checks_per_hour: DEFAULT_API_CHECKS_PER_HOUR,
            rules: AppRules::default(),
            sound_enabled: true,
            ui_sounds: true,
            hover_sounds: false,
            sound_volume: DEFAULT_VOLUME,
            pill_hidden: false,
            accent: Accent::default(),
            glass: true,
            storage_auto_clean: true,
            storage_limit_mb: 30,
            clean_only_marked: false,
            history_max_days: 0,
            use_gpu: true,
        }
    }
}

/// Reads and writes [`Prefs`].
pub struct PrefsStore {
    settings: Arc<dyn SettingsStore>,
}

fn parse_bool(value: Option<String>, default: bool) -> bool {
    match value.as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => default,
    }
}

fn bool_str(v: bool) -> &'static str {
    if v { "1" } else { "0" }
}

impl PrefsStore {
    /// Creates the store.
    pub fn new(settings: Arc<dyn SettingsStore>) -> Self {
        Self { settings }
    }

    /// Loads preferences, falling back to defaults for anything missing.
    pub fn load(&self) -> Result<Prefs, SettingsError> {
        let d = Prefs::default();
        Ok(Prefs {
            auto_enabled: parse_bool(self.settings.get(K_AUTO)?, d.auto_enabled),
            auto_pause_ms: self
                .settings
                .get(K_AUTO_PAUSE_MS)?
                .and_then(|v| v.parse::<u32>().ok())
                .map_or(d.auto_pause_ms, |v| v.clamp(1_500, 10_000)),
            underline_spelling: parse_bool(
                self.settings.get(K_UNDERLINE_SPELLING)?,
                d.underline_spelling,
            ),
            typing_anim_enabled: parse_bool(
                self.settings.get(K_TYPING_ANIM_ENABLED)?,
                d.typing_anim_enabled,
            ),
            typing_style: self
                .settings
                .get(K_TYPING_STYLE)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.typing_style, |v| if v <= 11 { v } else { 0 }),
            typing_opacity: self
                .settings
                .get(K_TYPING_OPACITY)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.typing_opacity, |v| v.clamp(10, 100)),
            loading_style: self
                .settings
                .get(K_LOADING_STYLE)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.loading_style, |v| if v <= 11 { v } else { 0 }),
            loading_opacity: self
                .settings
                .get(K_LOADING_OPACITY)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.loading_opacity, |v| v.clamp(30, 100)),
            preview_changes: parse_bool(self.settings.get(K_PREVIEW_CHANGES)?, d.preview_changes),
            preview_ms: self
                .settings
                .get(K_PREVIEW_MS)?
                .and_then(|v| v.parse::<u16>().ok())
                .map_or(d.preview_ms, |v| v.min(1_500)),
            api_auto_opt_in: parse_bool(self.settings.get(K_API_OPT_IN)?, d.api_auto_opt_in),
            api_mode: ApiMode::parse(self.settings.get(K_API_MODE)?.as_deref()),
            api_checks_per_hour: self
                .settings
                .get(K_API_CHECKS_PER_HOUR)?
                .and_then(|v| v.parse::<u16>().ok())
                .map_or(d.api_checks_per_hour, |v| {
                    v.clamp(MIN_API_CHECKS_PER_HOUR, MAX_API_CHECKS_PER_HOUR)
                }),
            rules: AppRules {
                blocked: AppRules::parse_list(&self.settings.get(K_BLOCKED)?.unwrap_or_default()),
                api_allowed: AppRules::parse_list(
                    &self.settings.get(K_API_ALLOWED)?.unwrap_or_default(),
                ),
                api_all_apps: parse_bool(self.settings.get(K_API_ALL)?, false),
            },
            sound_enabled: parse_bool(self.settings.get(K_SOUND)?, d.sound_enabled),
            ui_sounds: parse_bool(self.settings.get(K_UI_SOUNDS)?, d.ui_sounds),
            hover_sounds: parse_bool(self.settings.get(K_HOVER_SOUNDS)?, d.hover_sounds),
            sound_volume: self
                .settings
                .get(K_VOLUME)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.sound_volume, |v| v.min(100)),
            pill_hidden: parse_bool(self.settings.get(K_PILL_HIDDEN)?, d.pill_hidden),
            accent: Accent::parse(self.settings.get(K_ACCENT)?.as_deref()),
            glass: parse_bool(self.settings.get(K_GLASS)?, d.glass),
            storage_auto_clean: parse_bool(
                self.settings.get(K_STORAGE_AUTO_CLEAN)?,
                d.storage_auto_clean,
            ),
            storage_limit_mb: self
                .settings
                .get(K_STORAGE_LIMIT_MB)?
                .and_then(|v| v.parse::<u8>().ok())
                .map_or(d.storage_limit_mb, |v| v.clamp(20, 50)),
            clean_only_marked: parse_bool(
                self.settings.get(K_CLEAN_ONLY_MARKED)?,
                d.clean_only_marked,
            ),
            history_max_days: self
                .settings
                .get(K_HISTORY_MAX_DAYS)?
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(d.history_max_days),
            use_gpu: parse_bool(self.settings.get(K_USE_GPU)?, d.use_gpu),
        })
    }

    /// Writes every preference.
    pub fn save(&self, p: &Prefs) -> Result<(), SettingsError> {
        self.settings.set(K_AUTO, bool_str(p.auto_enabled))?;
        self.settings.set(
            K_AUTO_PAUSE_MS,
            &p.auto_pause_ms.clamp(1_500, 10_000).to_string(),
        )?;
        self.settings
            .set(K_UNDERLINE_SPELLING, bool_str(p.underline_spelling))?;
        self.settings
            .set(K_TYPING_ANIM_ENABLED, bool_str(p.typing_anim_enabled))?;
        self.settings.set(
            K_TYPING_STYLE,
            &(if p.typing_style <= 11 {
                p.typing_style
            } else {
                0
            })
            .to_string(),
        )?;
        self.settings.set(
            K_TYPING_OPACITY,
            &p.typing_opacity.clamp(10, 100).to_string(),
        )?;
        self.settings.set(
            K_LOADING_STYLE,
            &(if p.loading_style <= 11 {
                p.loading_style
            } else {
                0
            })
            .to_string(),
        )?;
        self.settings.set(
            K_LOADING_OPACITY,
            &p.loading_opacity.clamp(30, 100).to_string(),
        )?;
        self.settings
            .set(K_PREVIEW_CHANGES, bool_str(p.preview_changes))?;
        self.settings
            .set(K_PREVIEW_MS, &p.preview_ms.min(1_500).to_string())?;
        self.settings
            .set(K_API_OPT_IN, bool_str(p.api_auto_opt_in))?;
        self.settings.set(K_API_MODE, p.api_mode.as_str())?;
        self.settings.set(
            K_API_CHECKS_PER_HOUR,
            &p.api_checks_per_hour
                .clamp(MIN_API_CHECKS_PER_HOUR, MAX_API_CHECKS_PER_HOUR)
                .to_string(),
        )?;
        self.settings
            .set(K_API_ALL, bool_str(p.rules.api_all_apps))?;
        self.settings
            .set(K_API_ALLOWED, &AppRules::join_list(&p.rules.api_allowed))?;
        self.settings
            .set(K_BLOCKED, &AppRules::join_list(&p.rules.blocked))?;
        self.settings.set(K_SOUND, bool_str(p.sound_enabled))?;
        self.settings.set(K_UI_SOUNDS, bool_str(p.ui_sounds))?;
        self.settings
            .set(K_HOVER_SOUNDS, bool_str(p.hover_sounds))?;
        self.settings
            .set(K_VOLUME, &p.sound_volume.min(100).to_string())?;
        self.settings.set(K_PILL_HIDDEN, bool_str(p.pill_hidden))?;
        self.settings.set(K_ACCENT, p.accent.id())?;
        self.settings.set(K_GLASS, bool_str(p.glass))?;
        self.settings
            .set(K_STORAGE_AUTO_CLEAN, bool_str(p.storage_auto_clean))?;
        self.settings.set(
            K_STORAGE_LIMIT_MB,
            &p.storage_limit_mb.clamp(20, 50).to_string(),
        )?;
        self.settings
            .set(K_CLEAN_ONLY_MARKED, bool_str(p.clean_only_marked))?;
        self.settings
            .set(K_HISTORY_MAX_DAYS, &p.history_max_days.to_string())?;
        self.settings.set(K_USE_GPU, bool_str(p.use_gpu))?;
        Ok(())
    }

    /// Reads the version string recorded when the setup wizard was last finished.
    pub fn setup_done_version(&self) -> Result<Option<String>, SettingsError> {
        self.settings.get(K_SETUP_DONE_VERSION)
    }

    /// Records that the setup wizard was finished for `version`.
    pub fn set_setup_done_version(&self, version: &str) -> Result<(), SettingsError> {
        self.settings.set(K_SETUP_DONE_VERSION, version)
    }

    /// Reads the saved pill position for a monitor as fractions of its work area.
    pub fn pill_position(&self, monitor_key: &str) -> Result<Option<(f32, f32)>, SettingsError> {
        let Some(v) = self.settings.get(&format!("{K_POS_PREFIX}{monitor_key}"))? else {
            return Ok(None);
        };
        let mut it = v.split(',');
        let x = it.next().and_then(|s| s.parse::<f32>().ok());
        let y = it.next().and_then(|s| s.parse::<f32>().ok());
        Ok(x.zip(y)
            .map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))))
    }

    /// Saves the pill position for a monitor as fractions of its work area.
    pub fn set_pill_position(
        &self,
        monitor_key: &str,
        fx: f32,
        fy: f32,
    ) -> Result<(), SettingsError> {
        self.settings.set(
            &format!("{K_POS_PREFIX}{monitor_key}"),
            &format!("{:.4},{:.4}", fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::settings::SqliteSettingsStore;

    fn store() -> PrefsStore {
        let db = Arc::new(Db::open_in_memory().expect("db"));
        PrefsStore::new(Arc::new(SqliteSettingsStore::new(db)))
    }

    #[test]
    fn defaults_are_calm_and_private() {
        let p = store().load().expect("load");
        assert!(p.auto_enabled);
        assert!(!p.api_auto_opt_in, "API auto mode is opt-in");
        assert_eq!(p.api_mode, ApiMode::Smart);
        assert_eq!(p.api_checks_per_hour, DEFAULT_API_CHECKS_PER_HOUR);
        assert!(!p.rules.api_all_apps);
        assert!(p.sound_enabled);
        assert!(!p.pill_hidden);
        assert_eq!(p.accent, Accent::Cyber);
        assert!(p.use_gpu, "GPU acceleration is on by default");
    }

    #[test]
    fn prefs_round_trip() {
        let s = store();
        let p = Prefs {
            auto_enabled: false,
            api_auto_opt_in: true,
            api_mode: ApiMode::Economy,
            api_checks_per_hour: 240,
            rules: AppRules {
                blocked: vec!["code.exe".into()],
                api_allowed: vec!["notepad.exe".into()],
                api_all_apps: false,
            },
            sound_volume: 80,
            accent: Accent::Sage,
            use_gpu: false,
            ..Prefs::default()
        };
        s.save(&p).expect("save");
        assert_eq!(s.load().expect("load"), p);
    }

    #[test]
    fn pill_positions_are_remembered_per_monitor_and_clamped() {
        let s = store();
        assert_eq!(s.pill_position("DISPLAY1-1920x1080").expect("p"), None);
        s.set_pill_position("DISPLAY1-1920x1080", 0.5, 1.4)
            .expect("set");
        s.set_pill_position("DISPLAY2-2560x1440", 0.1, 0.2)
            .expect("set");
        assert_eq!(
            s.pill_position("DISPLAY1-1920x1080").expect("p"),
            Some((0.5, 1.0))
        );
        assert_eq!(
            s.pill_position("DISPLAY2-2560x1440").expect("p"),
            Some((0.1, 0.2))
        );
    }
}
