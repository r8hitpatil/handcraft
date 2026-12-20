//! Where auto mode may run.

use crate::inference::ApiFailure;

/// Programs where auto mode never runs, whatever the settings say.
const NEVER: &[&str] = &[
    "handcraft.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "conhost.exe",
    "windowsterminal.exe",
    "wt.exe",
    "mintty.exe",
    "alacritty.exe",
    "wezterm-gui.exe",
    "putty.exe",
    "keepass.exe",
    "keepassxc.exe",
    "1password.exe",
    "bitwarden.exe",
];

/// Per-app rules, stored in settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppRules {
    /// Process names the person paused auto mode for.
    pub blocked: Vec<String>,
    /// Process names allowed to use an API engine.
    pub api_allowed: Vec<String>,
    /// Allow an API engine in every app (chosen explicitly in the opt-in notice).
    pub api_all_apps: bool,
}

/// Why auto mode did not run in an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Terminals, password managers and Handcraft itself.
    Unsupported,
    /// The person paused auto mode for this app.
    Paused,
    /// An API engine is not allowed for this app.
    ApiNotAllowed,
}

impl AppRules {
    /// Checks whether auto mode may run in `process_name` with the given engine.
    pub fn check(&self, process_name: &str, cloud: bool) -> Result<(), Refusal> {
        let name = process_name.trim().to_ascii_lowercase();
        if name.is_empty() || NEVER.contains(&name.as_str()) {
            return Err(Refusal::Unsupported);
        }
        if self.blocked.iter().any(|b| b.eq_ignore_ascii_case(&name)) {
            return Err(Refusal::Paused);
        }
        if cloud
            && !self.api_all_apps
            && !self
                .api_allowed
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&name))
        {
            return Err(Refusal::ApiNotAllowed);
        }
        Ok(())
    }

    /// Parses a comma separated settings value.
    pub fn parse_list(value: &str) -> Vec<String> {
        value
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Joins a list for storage.
    pub fn join_list(list: &[String]) -> String {
        list.join(",")
    }
}

/// What the pill shows (single source of truth for copy; see the design plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoStatus {
    /// Nothing to show.
    Idle,
    /// A check is running.
    Checking,
    /// The local model is loading.
    WakingUp,
    /// Text was replaced.
    Fixed {
        /// Number of words changed.
        words: usize,
    },
    /// The last fix was swapped back to the user's original text.
    OriginalRestored,
    /// Original text was copied because the field changed since the fix.
    OriginalCopied,
    /// The engine saw nothing to fix.
    LooksGood,
    /// The result is waiting for the person to accept it.
    Suggestion {
        /// Number of words that would change.
        words: usize,
    },
    /// Non-English text, left alone.
    SkippedNotEnglish,
    /// No model and no API.
    NeedsSetup,
    /// Can't edit here, with the reason.
    CantEdit(&'static str),
    /// The engine failed, with a short label.
    EngineProblem(&'static str),
    /// An API provider failed, with the provider name and failure kind.
    ApiProblem {
        /// Human-readable provider name (e.g. `"DeepSeek"`).
        provider: &'static str,
        /// Failure category.
        kind: ApiFailure,
    },
    /// Hourly cloud auto-mode budget exhausted; local checks continue.
    ApiBudget,
}

impl AutoStatus {
    /// Text for the pill and the accessibility label.
    pub fn label(&self) -> String {
        match self {
            Self::Idle => String::new(),
            Self::Checking => "Checking".to_string(),
            Self::WakingUp => "Waking up".to_string(),
            Self::Fixed { words: 1 } => "Fixed 1 word".to_string(),
            Self::Fixed { words } => format!("Fixed {words} words"),
            Self::OriginalRestored => "Original restored".to_string(),
            Self::OriginalCopied => "Original copied, the text changed since".to_string(),
            Self::LooksGood => "Looks good".to_string(),
            Self::Suggestion { words: 1 } => "1 change ready".to_string(),
            Self::Suggestion { words } => format!("{words} changes ready"),
            Self::SkippedNotEnglish => "Not English · left alone".to_string(),
            Self::NeedsSetup => "Pick a model or connect an API to start".to_string(),
            Self::CantEdit(reason) => format!("Can't edit here · {reason}"),
            Self::EngineProblem(label) => (*label).to_string(),
            Self::ApiProblem { provider, kind } => match kind {
                ApiFailure::KeyRejected => format!("{provider} key rejected"),
                ApiFailure::ModelNotFound => format!("{provider} model not found"),
                ApiFailure::Offline => "Offline".to_string(),
                ApiFailure::RateLimited => "Rate limited · retrying soon".to_string(),
                ApiFailure::Timeout => format!("{provider} is slow · timed out"),
                ApiFailure::Server => format!("{provider} unavailable"),
                ApiFailure::InsecureUrl => format!("{provider} address not allowed"),
                ApiFailure::Other => format!("{provider} error"),
            },
            Self::ApiBudget => "API limit reached · local checks only".to_string(),
        }
    }

    /// `true` for states that must stay visible until acted on or replaced.
    pub fn is_sticky(&self) -> bool {
        matches!(
            self,
            Self::Suggestion { .. } | Self::NeedsSetup | Self::Checking | Self::WakingUp
        )
    }
}

impl From<ApiFailure> for AutoStatus {
    fn from(f: ApiFailure) -> Self {
        Self::EngineProblem(f.short_label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_and_self_are_never_allowed() {
        let r = AppRules::default();
        assert_eq!(
            r.check("WindowsTerminal.exe", false),
            Err(Refusal::Unsupported)
        );
        assert_eq!(r.check("handcraft.exe", false), Err(Refusal::Unsupported));
        assert_eq!(r.check("", false), Err(Refusal::Unsupported));
        assert!(r.check("notepad.exe", false).is_ok());
    }

    #[test]
    fn paused_apps_are_skipped_case_insensitively() {
        let r = AppRules {
            blocked: vec!["code.exe".into()],
            ..AppRules::default()
        };
        assert_eq!(r.check("Code.exe", false), Err(Refusal::Paused));
    }

    #[test]
    fn api_needs_allow_list_or_all_apps() {
        let mut r = AppRules::default();
        assert_eq!(r.check("notepad.exe", true), Err(Refusal::ApiNotAllowed));
        r.api_allowed.push("notepad.exe".into());
        assert!(r.check("notepad.exe", true).is_ok());
        assert_eq!(r.check("word.exe", true), Err(Refusal::ApiNotAllowed));
        r.api_all_apps = true;
        assert!(r.check("word.exe", true).is_ok());
        assert!(AppRules::default().check("word.exe", false).is_ok());
    }

    #[test]
    fn list_round_trips() {
        let l = AppRules::parse_list(" Code.exe, ,notepad.exe ");
        assert_eq!(l, ["code.exe", "notepad.exe"]);
        assert_eq!(AppRules::parse_list(&AppRules::join_list(&l)), l);
    }

    #[test]
    fn labels_match_the_design_copy() {
        assert_eq!(AutoStatus::Fixed { words: 1 }.label(), "Fixed 1 word");
        assert_eq!(AutoStatus::Fixed { words: 3 }.label(), "Fixed 3 words");
        assert_eq!(AutoStatus::LooksGood.label(), "Looks good");
        assert_eq!(
            AutoStatus::NeedsSetup.label(),
            "Pick a model or connect an API to start"
        );
        assert_eq!(
            AutoStatus::CantEdit("password field").label(),
            "Can't edit here · password field"
        );
        assert!(AutoStatus::NeedsSetup.is_sticky());
        assert!(!AutoStatus::LooksGood.is_sticky());
    }
}
