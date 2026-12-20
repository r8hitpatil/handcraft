//! Settings page handlers (first-run autostart reconciliation and startup toggle).

use std::path::PathBuf;
use std::sync::Arc;

use slint::Weak;

use crate::MainWindow;
use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};

/// Settings key tracking whether first-run autostart initialization has completed.
const FIRST_RUN_DONE_KEY: &str = "first_run_done";

/// Loads settings, reconciles first-run autostart, and pushes state to `MainWindow`.
pub async fn handle_load_settings(state: Arc<AppState>, weak: Weak<MainWindow>) {
    match state.settings.get(FIRST_RUN_DONE_KEY) {
        Ok(None) => {
            if let Err(err) = state.autostart.set_enabled(true) {
                tracing::warn!(error = %err, "failed to enable autostart on first run");
            }
            if let Err(err) = state.settings.set(FIRST_RUN_DONE_KEY, "1") {
                tracing::warn!(error = %err, "failed to persist first_run_done flag");
            }
        }
        Ok(Some(_)) => {}
        Err(err) => {
            tracing::warn!(error = %err, "failed to read first_run_done setting");
        }
    }

    let enabled = match state.autostart.is_enabled() {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(error = %err, "failed to query OS autostart state");
            false
        }
    };

    push_run_on_startup(&weak, enabled);
    crate::ui::auto::push_prefs(&weak, &state.prefs_now());
    crate::ui::auto::push_storage_status(&state, &weak);
    crate::ui::auto::push_api_usage(&state, &weak);

    // Restore the saved engine (API key comes from the OS vault, never from a file).
    state.apply_engine_choice().await;
    if let Ok(Some(api)) = state.engine_cfg.api_settings() {
        let idx = handcraft_core::inference::ApiProvider::ALL
            .iter()
            .position(|p| *p == api.provider)
            .unwrap_or(0) as i32;
        let base = api.base_url.unwrap_or_default();
        let model = if api.model.is_empty() {
            api.provider.default_model().to_string()
        } else {
            api.model
        };
        let weak_restore = weak.clone();
        // Intentionally ignore: UI event loop may have already exited during shutdown.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak_restore.upgrade() {
                win.set_api_provider_index(idx);
                win.set_api_base_url(base.into());
                win.set_api_model(model.into());
            }
        });
    }
    push_api_state(&state, &weak);
}

/// Updates OS autostart registration and reconciles the UI toggle.
pub async fn handle_set_run_on_startup(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    enabled: bool,
) {
    match state.autostart.set_enabled(enabled) {
        Ok(()) => {
            tracing::info!(enabled, "updated autostart setting");
            push_run_on_startup(&weak, enabled);
            let msg = if enabled {
                "Start with Windows enabled"
            } else {
                "Start with Windows disabled"
            };
            show_toast(&weak, msg, ToastKind::Success);
        }
        Err(err) => {
            tracing::warn!(error = %err, enabled, "failed to update autostart setting");
            let actual = state.autostart.is_enabled().unwrap_or(!enabled);
            push_run_on_startup(&weak, actual);
            show_toast(&weak, err.to_string(), ToastKind::Error);
        }
    }
}

/// Imports a local GGUF file and marks it as the active model.
pub async fn handle_import_and_activate_model(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    path: PathBuf,
) {
    let installed = match state.models.import_local_gguf(&path) {
        Ok(model) => model,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to import local model");
            show_toast(&weak, err.to_string(), ToastKind::Error);
            return;
        }
    };

    if let Err(err) = state.models.set_active(&installed.model_id) {
        tracing::warn!(
            model_id = %installed.model_id,
            error = %err,
            "failed to activate imported model"
        );
        show_toast(&weak, err.to_string(), ToastKind::Error);
        return;
    }

    if let Some(config) = state.model_config_for(&installed) {
        state.set_active_model_config(Some(config));
    }

    tracing::info!(model_id = %installed.model_id, "imported and activated local model");
    show_toast(
        &weak,
        format!("Activated model: {}", installed.model_id),
        ToastKind::Success,
    );
}

fn push_run_on_startup(weak: &Weak<MainWindow>, enabled: bool) {
    let weak = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_run_on_startup(enabled);
        }
    });
}

/// Pushes the connected-API state (never the key) to the settings page.
pub fn push_api_state(state: &AppState, weak: &Weak<MainWindow>) {
    let connected = matches!(state.engine_cfg.api_config(), Ok(Some(_)))
        && matches!(
            state.engine_cfg.choice(),
            Ok(handcraft_core::engine_config::EngineChoice::Api)
        );
    let saved = state.engine_cfg.api_settings().ok().flatten();
    let (saved_idx, saved_model) = match saved.as_ref() {
        Some(api) if connected => {
            let idx = handcraft_core::inference::ApiProvider::ALL
                .iter()
                .position(|p| *p == api.provider)
                .unwrap_or(0) as i32;
            let model = if api.model.is_empty() {
                api.provider.default_model().to_string()
            } else {
                api.model.clone()
            };
            (idx, model)
        }
        _ => (-1, String::new()),
    };
    let text = match saved {
        Some(api) if connected => format!(
            "Connected: {} ({}). Local model unloaded. Text you fix is sent to this provider.",
            api.provider.display_name(),
            if api.model.is_empty() {
                api.provider.default_model()
            } else {
                api.model.as_str()
            }
        ),
        _ => "Local model mode. Nothing leaves this PC.".to_string(),
    };
    let ready = state.readiness().is_ready();
    let weak = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_api_connected(connected);
            win.set_api_status_text(text.into());
            win.set_saved_api_provider_index(saved_idx);
            win.set_saved_api_model(saved_model.into());
            win.set_setup_engine_ready(ready);
        }
    });
}

fn set_api_status(weak: &Weak<MainWindow>, text: String, clear_key: bool) {
    let weak = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_api_status_text(text.into());
            if clear_key {
                win.set_api_key(slint::SharedString::default());
            }
        }
    });
}

fn build_api_settings(
    provider_index: i32,
    base_url: &str,
    model: &str,
) -> Result<handcraft_core::engine_config::ApiSettings, &'static str> {
    use handcraft_core::inference::{ApiProvider, normalize_model_name};
    let provider = ApiProvider::from_index(provider_index);
    let base = base_url.trim();
    if provider == ApiProvider::Custom && base.is_empty() {
        return Err("Enter the base URL of your provider.");
    }
    let model = normalize_model_name(provider, model)?;
    Ok(handcraft_core::engine_config::ApiSettings {
        provider,
        model,
        base_url: (provider == ApiProvider::Custom).then(|| base.to_string()),
    })
}

fn resolve_api_key(
    state: &AppState,
    provider: handcraft_core::inference::ApiProvider,
    typed_key: &str,
) -> Option<handcraft_core::secret_vault::Zeroizing<String>> {
    let trimmed = typed_key.trim();
    if !trimmed.is_empty() {
        return Some(handcraft_core::secret_vault::Zeroizing::new(
            trimmed.to_string(),
        ));
    }
    state.engine_cfg.api_key(provider).ok().flatten()
}

async fn test_api_connection(
    state: &AppState,
    api: &handcraft_core::engine_config::ApiSettings,
    key: &str,
) -> Result<(), handcraft_core::inference::InferenceError> {
    use handcraft_core::inference::{ApiConfig, ApiInferenceEngine};
    let mut cfg = ApiConfig::new(api.provider, key, api.model.clone())
        .with_command_hook(Arc::clone(&state.api_command_hook));
    if let Some(url) = api.base_url.as_deref() {
        cfg = cfg.with_base_url(url);
    }
    ApiInferenceEngine::new(cfg)
        .test_connection()
        .await
        .map(|_| ())
}

/// Tests the typed key (or the saved vault key if empty) and model without saving anything.
pub async fn handle_test_api(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    provider_index: i32,
    base_url: String,
    api_key: String,
    model: String,
) {
    let api = match build_api_settings(provider_index, &base_url, &model) {
        Ok(api) => api,
        Err(msg) => {
            set_api_status(&weak, msg.to_string(), false);
            return;
        }
    };
    let Some(key) = resolve_api_key(&state, api.provider, &api_key) else {
        set_api_status(&weak, "Enter an API key to test.".to_string(), false);
        return;
    };
    set_api_status(&weak, "Testing…".to_string(), false);
    let text = match test_api_connection(&state, &api, key.as_str()).await {
        Ok(_) => "The key and model work.".to_string(),
        Err(err) => format!("Test failed: {err}"),
    };
    set_api_status(&weak, text, false);
}

/// Connects an API: checks it, stores the key in the OS vault only, and frees the local model.
pub async fn handle_connect_api(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    provider_index: i32,
    base_url: String,
    api_key: String,
    model: String,
) {
    use handcraft_core::engine_config::EngineChoice;
    let api = match build_api_settings(provider_index, &base_url, &model) {
        Ok(api) => api,
        Err(msg) => {
            set_api_status(&weak, msg.to_string(), false);
            return;
        }
    };
    let Some(key) = resolve_api_key(&state, api.provider, &api_key) else {
        set_api_status(&weak, "Enter an API key.".to_string(), false);
        return;
    };
    set_api_status(&weak, "Checking the key…".to_string(), false);
    if let Err(err) = test_api_connection(&state, &api, key.as_str()).await {
        set_api_status(&weak, format!("Not connected: {err}"), false);
        return;
    }
    if let Err(err) = state.engine_cfg.save_api(&api, key.as_str()) {
        tracing::warn!(error = %err, "failed to store api settings");
        set_api_status(&weak, format!("Could not store the key: {err}"), false);
        return;
    }
    if let Err(err) = state.engine_cfg.set_choice(EngineChoice::Api) {
        tracing::warn!(error = %err, "failed to store engine choice");
    }
    state.apply_engine_choice().await;
    if let Some(auto) = state.auto.get() {
        auto.reset_backoff();
    }
    let normalized_model = api.model.clone();
    let weak_model = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_model.upgrade() {
            win.set_api_model(normalized_model.into());
        }
    });
    push_api_state(&state, &weak);
    // The key now lives in the vault; drop it from the text box.
    set_api_status(
        &weak,
        match state.engine_cfg.api_settings() {
            Ok(Some(a)) => format!(
                "Connected: {} ({}). Local model unloaded. Text you fix is sent to this provider.",
                a.provider.display_name(),
                a.model
            ),
            _ => "Connected.".to_string(),
        },
        true,
    );
    show_toast(&weak, "API connected", ToastKind::Success);
    if !state.prefs_now().api_auto_opt_in {
        let provider = api.provider.display_name().to_string();
        let weak_consent = weak.clone();
        // Intentionally ignore: UI event loop may have already exited during shutdown.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak_consent.upgrade() {
                win.set_api_consent_provider(provider.into());
                win.set_show_api_consent(true);
            }
        });
    }
}

async fn update_model_with_probe<F, Fut>(
    engine_cfg: &handcraft_core::engine_config::EngineConfigStore,
    provider_index: i32,
    base_url: &str,
    model: &str,
    probe: F,
) -> Result<handcraft_core::engine_config::ApiSettings, String>
where
    F: FnOnce(
        handcraft_core::engine_config::ApiSettings,
        handcraft_core::secret_vault::Zeroizing<String>,
    ) -> Fut,
    Fut: std::future::Future<Output = Result<(), handcraft_core::inference::InferenceError>>,
{
    use handcraft_core::engine_config::EngineChoice;
    if !matches!(engine_cfg.choice(), Ok(EngineChoice::Api)) {
        return Err("Connect an API first.".to_string());
    }
    let api = build_api_settings(provider_index, base_url, model).map_err(str::to_string)?;
    let key = engine_cfg
        .api_key(api.provider)
        .map_err(|e| format!("Could not read the saved key: {e}"))?
        .ok_or_else(|| {
            "No saved API key for this provider. Enter your key and connect.".to_string()
        })?;
    probe(api.clone(), key.clone())
        .await
        .map_err(|err| format!("Model update failed: {err}"))?;
    engine_cfg
        .save_api(&api, key.as_str())
        .map_err(|e| format!("Could not store the model: {e}"))?;
    Ok(api)
}

/// Updates the active API model using the key already stored in the OS vault.
pub async fn handle_update_model(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    provider_index: i32,
    base_url: String,
    model: String,
) {
    set_api_status(&weak, "Checking the model…".to_string(), false);
    let state_for_probe = Arc::clone(&state);
    let result = update_model_with_probe(
        &state.engine_cfg,
        provider_index,
        &base_url,
        &model,
        |api, key| async move { test_api_connection(&state_for_probe, &api, key.as_str()).await },
    )
    .await;

    let api = match result {
        Ok(api) => api,
        Err(msg) => {
            set_api_status(&weak, msg, false);
            return;
        }
    };

    state.apply_engine_choice().await;
    if let Some(auto) = state.auto.get() {
        auto.reset_backoff();
    }
    let normalized_model = api.model;
    let weak_model = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_model.upgrade() {
            win.set_api_model(normalized_model.into());
        }
    });
    push_api_state(&state, &weak);
    show_toast(&weak, "Model updated", ToastKind::Success);
}

/// Disconnects the API, deletes its key from the vault and returns to the local model.
pub async fn handle_disconnect_api(state: Arc<AppState>, weak: Weak<MainWindow>) {
    if let Err(err) = state.engine_cfg.clear_api() {
        tracing::warn!(error = %err, "failed to clear api settings");
    }
    state.apply_engine_choice().await;
    if let Some(auto) = state.auto.get() {
        auto.reset_backoff();
    }
    push_api_state(&state, &weak);
    show_toast(&weak, "Back to the local model", ToastKind::Success);
}

/// Recommends the local model that suits this PC (from the hardware probe).
pub async fn handle_recommend_local(state: Arc<AppState>, weak: Weak<MainWindow>) {
    let text = match crate::ui::models::recommended_model(&state).await {
        Some((_, label)) => format!("Recommended for this PC: {label}"),
        None => "Open the Models tab to see what fits this PC.".to_string(),
    };
    let weak2 = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak2.upgrade() {
            win.set_api_recommendation(text.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    use handcraft_core::db::Db;
    use handcraft_core::engine_config::{ApiSettings, EngineChoice, EngineConfigStore};
    use handcraft_core::inference::{ApiFailure, ApiProvider, InferenceError};
    use handcraft_core::secret_vault::{SecretVault, VaultError, Zeroizing};
    use handcraft_core::settings::{SettingsStore, SqliteSettingsStore};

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

    fn test_engine_store() -> EngineConfigStore {
        let db = Arc::new(Db::open_in_memory().expect("db"));
        let settings: Arc<dyn SettingsStore> = Arc::new(SqliteSettingsStore::new(db));
        let vault = Arc::new(MemVault::default());
        EngineConfigStore::new(settings, vault)
    }

    #[test]
    fn build_api_settings_validates_model_and_custom_url() {
        assert_eq!(build_api_settings(2, "", ""), Err("Enter the model name."));
        assert!(build_api_settings(2, "", "gpt 4o").is_err());
        assert_eq!(
            build_api_settings(6, "   ", "openai/gpt-4o-mini"),
            Err("Enter the base URL of your provider.")
        );
        let ok = build_api_settings(2, "", " \"gpt-4o-mini\" ").expect("valid");
        assert_eq!(ok.provider, ApiProvider::OpenAi);
        assert_eq!(ok.model, "gpt-4o-mini");
        assert_eq!(ok.base_url, None);
    }

    #[tokio::test]
    async fn failed_model_update_keeps_saved_model_unchanged() {
        let store = test_engine_store();
        let initial = ApiSettings {
            provider: ApiProvider::OpenAi,
            model: "gpt-4o-mini".to_string(),
            base_url: None,
        };
        store.save_api(&initial, "sk-test-123456").expect("save");
        store.set_choice(EngineChoice::Api).expect("choice");

        let err = update_model_with_probe(&store, 2, "", "gpt-zzz-9", |_, _| async {
            Err(InferenceError::Api(ApiFailure::ModelNotFound))
        })
        .await
        .expect_err("should fail");
        assert!(err.contains("wasn't found"));

        let saved = store.api_settings().expect("read").expect("some");
        assert_eq!(saved.model, "gpt-4o-mini");
        assert_eq!(
            store
                .api_key(ApiProvider::OpenAi)
                .expect("key")
                .expect("some")
                .as_str(),
            "sk-test-123456"
        );
    }

    #[tokio::test]
    async fn successful_model_update_replaces_model_using_vault_key() {
        let store = test_engine_store();
        let initial = ApiSettings {
            provider: ApiProvider::OpenAi,
            model: "gpt-4o-mini".to_string(),
            base_url: None,
        };
        store.save_api(&initial, "sk-test-123456").expect("save");
        store.set_choice(EngineChoice::Api).expect("choice");

        let updated =
            update_model_with_probe(&store, 2, "", "gpt-4.1-mini", |api, key| async move {
                assert_eq!(api.model, "gpt-4.1-mini");
                assert_eq!(key.as_str(), "sk-test-123456");
                Ok(())
            })
            .await
            .expect("update");
        assert_eq!(updated.model, "gpt-4.1-mini");
        let saved = store.api_settings().expect("read").expect("some");
        assert_eq!(saved.model, "gpt-4.1-mini");
    }
}
