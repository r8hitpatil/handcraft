//! Which engine answers requests (local model or third-party API), and whether it is ready.
//!
//! Non-secret choices live in the settings table. The API key lives only in the OS secret vault.

use std::sync::Arc;

use thiserror::Error;
use zeroize::Zeroizing;

use crate::inference::{ApiConfig, ApiProvider};
use crate::secret_vault::{SecretVault, VaultError};
use crate::settings::{SettingsError, SettingsStore};

const KEY_CHOICE: &str = "engine.choice";
const KEY_PROVIDER: &str = "api.provider";
const KEY_MODEL: &str = "api.model";
const KEY_BASE_URL: &str = "api.base_url";

/// Which engine is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineChoice {
    /// The offline local model (default).
    #[default]
    Local,
    /// A third-party API provider.
    Api,
}

impl EngineChoice {
    /// Stable settings value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Api => "api",
        }
    }

    /// Parses a settings value, defaulting to [`EngineChoice::Local`].
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("api") => Self::Api,
            _ => Self::Local,
        }
    }
}

/// Whether the active engine can answer a request right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// No local model is installed and no API is connected.
    NeedsSetup,
    /// A local model is installed and selected.
    Local {
        /// Installed model id.
        model_id: String,
    },
    /// An API provider is connected.
    Api {
        /// Provider label, for example `Gemini`.
        provider: &'static str,
    },
}

impl Readiness {
    /// Decides readiness from the user's choice and what is available.
    pub fn resolve(
        choice: EngineChoice,
        local_model_id: Option<&str>,
        api: Option<&ApiSettings>,
        has_key: bool,
    ) -> Self {
        let connected_api = api.filter(|_| has_key).map(|a| Self::Api {
            provider: a.provider.display_name(),
        });
        let local = local_model_id.map(|id| Self::Local {
            model_id: id.to_string(),
        });
        match choice {
            EngineChoice::Api => connected_api.or(local),
            EngineChoice::Local => local.or(connected_api),
        }
        .unwrap_or(Self::NeedsSetup)
    }

    /// `true` when a request can be sent.
    pub fn is_ready(&self) -> bool {
        !matches!(self, Self::NeedsSetup)
    }

    /// `true` when text would leave this PC.
    pub fn is_cloud(&self) -> bool {
        matches!(self, Self::Api { .. })
    }
}

/// Why [`toggle_target`] refused to switch engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleRefusal {
    /// No API settings or key is configured.
    NoApi,
    /// No local model is installed.
    NoLocal,
    /// Neither an API nor a local model is available.
    NothingAvailable,
}

/// Decides which engine to switch to on a user toggle, or why switching is refused.
pub fn toggle_target(
    current: EngineChoice,
    local_available: bool,
    api_available: bool,
) -> Result<EngineChoice, ToggleRefusal> {
    match current {
        EngineChoice::Local => {
            if api_available {
                Ok(EngineChoice::Api)
            } else if local_available {
                Err(ToggleRefusal::NoApi)
            } else {
                Err(ToggleRefusal::NothingAvailable)
            }
        }
        EngineChoice::Api => {
            if local_available {
                Ok(EngineChoice::Local)
            } else if api_available {
                Err(ToggleRefusal::NoLocal)
            } else {
                Err(ToggleRefusal::NothingAvailable)
            }
        }
    }
}

/// Non-secret API settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiSettings {
    /// Provider.
    pub provider: ApiProvider,
    /// Model identifier (empty = provider default).
    pub model: String,
    /// Base URL for [`ApiProvider::Custom`].
    pub base_url: Option<String>,
}

/// Errors from reading or writing engine configuration.
#[derive(Debug, Error)]
pub enum EngineConfigError {
    /// Settings database failure.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// Secret vault failure.
    #[error(transparent)]
    Vault(#[from] VaultError),
    /// The stored key was not valid UTF-8.
    #[error("The stored API key could not be read.")]
    BadKey,
}

/// Persists the engine choice, API settings and API key.
pub struct EngineConfigStore {
    settings: Arc<dyn SettingsStore>,
    vault: Arc<dyn SecretVault>,
}

impl EngineConfigStore {
    /// Creates the store.
    pub fn new(settings: Arc<dyn SettingsStore>, vault: Arc<dyn SecretVault>) -> Self {
        Self { settings, vault }
    }

    fn vault_name(provider: ApiProvider) -> String {
        format!("handcraft.api.key.{}", provider.id())
    }

    /// Returns the stored engine choice.
    pub fn choice(&self) -> Result<EngineChoice, EngineConfigError> {
        Ok(EngineChoice::parse(
            self.settings.get(KEY_CHOICE)?.as_deref(),
        ))
    }

    /// Stores the engine choice.
    pub fn set_choice(&self, choice: EngineChoice) -> Result<(), EngineConfigError> {
        self.settings.set(KEY_CHOICE, choice.as_str())?;
        Ok(())
    }

    /// Returns stored API settings, if an API was ever connected.
    pub fn api_settings(&self) -> Result<Option<ApiSettings>, EngineConfigError> {
        let Some(id) = self.settings.get(KEY_PROVIDER)? else {
            return Ok(None);
        };
        let Some(provider) = ApiProvider::from_id(&id) else {
            return Ok(None);
        };
        Ok(Some(ApiSettings {
            provider,
            model: self.settings.get(KEY_MODEL)?.unwrap_or_default(),
            base_url: self.settings.get(KEY_BASE_URL)?.filter(|u| !u.is_empty()),
        }))
    }

    /// Stores API settings and the key (the key goes to the OS vault only).
    pub fn save_api(&self, api: &ApiSettings, key: &str) -> Result<(), EngineConfigError> {
        self.vault
            .set(&Self::vault_name(api.provider), key.trim().as_bytes())?;
        self.settings.set(KEY_PROVIDER, api.provider.id())?;
        self.settings.set(KEY_MODEL, &api.model)?;
        self.settings
            .set(KEY_BASE_URL, api.base_url.as_deref().unwrap_or(""))?;
        Ok(())
    }

    /// Reads the API key for `provider` from the vault.
    pub fn api_key(
        &self,
        provider: ApiProvider,
    ) -> Result<Option<Zeroizing<String>>, EngineConfigError> {
        let Some(bytes) = self.vault.get(&Self::vault_name(provider))? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes.to_vec()).map_err(|_| EngineConfigError::BadKey)?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(Zeroizing::new(text)))
    }

    /// Builds a ready-to-use [`ApiConfig`] from stored settings and the vault key.
    pub fn api_config(&self) -> Result<Option<ApiConfig>, EngineConfigError> {
        let Some(api) = self.api_settings()? else {
            return Ok(None);
        };
        let Some(key) = self.api_key(api.provider)? else {
            return Ok(None);
        };
        let mut cfg = ApiConfig::new(api.provider, key.as_str(), api.model);
        if let Some(url) = api.base_url {
            cfg = cfg.with_base_url(url);
        }
        Ok(Some(cfg))
    }

    /// Removes the key for the stored provider and forgets the API settings.
    pub fn clear_api(&self) -> Result<(), EngineConfigError> {
        if let Some(api) = self.api_settings()? {
            self.vault.delete(&Self::vault_name(api.provider))?;
        }
        self.settings.delete(KEY_PROVIDER)?;
        self.settings.delete(KEY_MODEL)?;
        self.settings.delete(KEY_BASE_URL)?;
        self.settings
            .set(KEY_CHOICE, EngineChoice::Local.as_str())?;
        Ok(())
    }

    /// Resolves readiness for the current stored configuration.
    pub fn readiness(&self, local_model_id: Option<&str>) -> Result<Readiness, EngineConfigError> {
        let api = self.api_settings()?;
        let has_key = match &api {
            Some(a) => self.api_key(a.provider)?.is_some(),
            None => false,
        };
        Ok(Readiness::resolve(
            self.choice()?,
            local_model_id,
            api.as_ref(),
            has_key,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::db::Db;
    use crate::settings::SqliteSettingsStore;

    const TEST_KEY: &str = "test-key-value-123";

    #[derive(Default)]
    struct MemVault(Mutex<HashMap<String, Vec<u8>>>);

    impl SecretVault for MemVault {
        fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError> {
            Ok(self
                .0
                .lock()
                .expect("lock")
                .get(name)
                .cloned()
                .map(Zeroizing::new))
        }
        fn set(&self, name: &str, secret: &[u8]) -> Result<(), VaultError> {
            self.0
                .lock()
                .expect("lock")
                .insert(name.to_owned(), secret.to_vec());
            Ok(())
        }
        fn delete(&self, name: &str) -> Result<(), VaultError> {
            self.0.lock().expect("lock").remove(name);
            Ok(())
        }
    }

    fn store() -> (EngineConfigStore, Arc<dyn SettingsStore>, Arc<MemVault>) {
        let db = Arc::new(Db::open_in_memory().expect("db"));
        let settings: Arc<dyn SettingsStore> = Arc::new(SqliteSettingsStore::new(db));
        let vault = Arc::new(MemVault::default());
        (
            EngineConfigStore::new(Arc::clone(&settings), vault.clone()),
            settings,
            vault,
        )
    }

    #[test]
    fn nothing_installed_and_no_api_needs_setup() {
        let (s, _, _) = store();
        assert_eq!(s.readiness(None).expect("r"), Readiness::NeedsSetup);
        assert!(!Readiness::NeedsSetup.is_ready());
    }

    #[test]
    fn local_model_makes_local_ready() {
        let (s, _, _) = store();
        assert_eq!(
            s.readiness(Some("qwen")).expect("r"),
            Readiness::Local {
                model_id: "qwen".into()
            }
        );
    }

    #[test]
    fn api_key_is_saved_in_vault_never_in_settings() {
        let (s, settings, vault) = store();
        let api = ApiSettings {
            provider: ApiProvider::OpenAi,
            model: "gpt-4o-mini".into(),
            base_url: None,
        };
        s.save_api(&api, &format!("  {TEST_KEY}  ")).expect("save");
        s.set_choice(EngineChoice::Api).expect("choice");

        for key in [KEY_CHOICE, KEY_PROVIDER, KEY_MODEL, KEY_BASE_URL] {
            let v = settings.get(key).expect("get").unwrap_or_default();
            assert!(!v.contains(TEST_KEY), "{key} leaked the key");
        }
        assert!(vault.get("handcraft.api.key.openai").expect("v").is_some());
        assert_eq!(
            s.api_key(ApiProvider::OpenAi)
                .expect("k")
                .expect("some")
                .as_str(),
            TEST_KEY
        );
        assert_eq!(
            s.readiness(None).expect("r"),
            Readiness::Api { provider: "OpenAI" }
        );
        assert!(s.readiness(None).expect("r").is_cloud());
    }

    #[test]
    fn api_choice_without_key_falls_back_to_local_or_setup() {
        let (s, settings, _) = store();
        settings.set(KEY_PROVIDER, "openai").expect("set");
        s.set_choice(EngineChoice::Api).expect("choice");
        assert_eq!(s.readiness(None).expect("r"), Readiness::NeedsSetup);
        assert_eq!(
            s.readiness(Some("m")).expect("r"),
            Readiness::Local {
                model_id: "m".into()
            }
        );
    }

    #[test]
    fn clear_api_removes_key_and_returns_to_local() {
        let (s, _, vault) = store();
        let api = ApiSettings {
            provider: ApiProvider::Gemini,
            model: String::new(),
            base_url: None,
        };
        s.save_api(&api, "k").expect("save");
        s.clear_api().expect("clear");
        assert!(vault.get("handcraft.api.key.gemini").expect("v").is_none());
        assert_eq!(s.choice().expect("c"), EngineChoice::Local);
        assert!(s.api_config().expect("cfg").is_none());
    }

    #[test]
    fn toggle_target_covers_all_combinations() {
        assert_eq!(
            toggle_target(EngineChoice::Local, true, true),
            Ok(EngineChoice::Api)
        );
        assert_eq!(
            toggle_target(EngineChoice::Local, false, true),
            Ok(EngineChoice::Api)
        );
        assert_eq!(
            toggle_target(EngineChoice::Local, true, false),
            Err(ToggleRefusal::NoApi)
        );
        assert_eq!(
            toggle_target(EngineChoice::Local, false, false),
            Err(ToggleRefusal::NothingAvailable)
        );
        assert_eq!(
            toggle_target(EngineChoice::Api, true, true),
            Ok(EngineChoice::Local)
        );
        assert_eq!(
            toggle_target(EngineChoice::Api, true, false),
            Ok(EngineChoice::Local)
        );
        assert_eq!(
            toggle_target(EngineChoice::Api, false, true),
            Err(ToggleRefusal::NoLocal)
        );
        assert_eq!(
            toggle_target(EngineChoice::Api, false, false),
            Err(ToggleRefusal::NothingAvailable)
        );
    }

    #[test]
    fn toggling_to_local_and_back_preserves_api_key_and_settings() {
        let (s, _, vault) = store();
        let api = ApiSettings {
            provider: ApiProvider::OpenAi,
            model: "gpt-4o-mini".into(),
            base_url: None,
        };
        s.save_api(&api, TEST_KEY).expect("save");
        s.set_choice(EngineChoice::Api).expect("api");
        assert_eq!(
            s.readiness(Some("qwen")).expect("r"),
            Readiness::Api { provider: "OpenAI" }
        );

        s.set_choice(EngineChoice::Local).expect("local");
        assert_eq!(
            s.readiness(Some("qwen")).expect("r"),
            Readiness::Local {
                model_id: "qwen".into()
            }
        );
        assert!(vault.get("handcraft.api.key.openai").expect("v").is_some());
        assert!(s.api_config().expect("cfg").is_some());

        s.set_choice(EngineChoice::Api).expect("api again");
        assert_eq!(
            s.readiness(Some("qwen")).expect("r"),
            Readiness::Api { provider: "OpenAI" }
        );
        assert_eq!(
            s.api_key(ApiProvider::OpenAi)
                .expect("k")
                .expect("some")
                .as_str(),
            TEST_KEY
        );
    }
}
