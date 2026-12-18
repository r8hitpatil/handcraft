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

    // Restore the saved engine (API key comes from the OS vault, never from a file).
    state.apply_engine_choice().await;
    push_api_state(&state, &weak);
    if let Ok(Some(api)) = state.engine_cfg.api_settings() {
        let idx = handcraft_core::inference::ApiProvider::ALL
            .iter()
            .position(|p| *p == api.provider)
            .unwrap_or(0) as i32;
        let base = api.base_url.clone().unwrap_or_default();
        handle_fetch_models(Arc::clone(&state), weak.clone(), idx, base, String::new()).await;
        push_api_state(&state, &weak);
    }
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
    let text = match state.engine_cfg.api_settings() {
        Ok(Some(api)) if connected => format!(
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
    use handcraft_core::inference::ApiProvider;
    let provider = ApiProvider::from_index(provider_index);
    let base = base_url.trim();
    if provider == ApiProvider::Custom && base.is_empty() {
        return Err("Enter the base URL of your provider.");
    }
    Ok(handcraft_core::engine_config::ApiSettings {
        provider,
        model: model.trim().to_string(),
        base_url: (provider == ApiProvider::Custom).then(|| base.to_string()),
    })
}

/// Loads the provider's live model list (fastest first) into the model drop-down.
pub async fn handle_fetch_models(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    provider_index: i32,
    base_url: String,
    api_key: String,
) {
    use handcraft_core::inference::{ApiConfig, list_models};
    let mut key = api_key.trim().to_string();
    if key.is_empty() {
        // Nothing typed: use the key saved in the OS vault for this provider.
        let provider = handcraft_core::inference::ApiProvider::from_index(provider_index);
        if let Ok(Some(saved)) = state.engine_cfg.api_key(provider) {
            key = saved.to_string();
        }
    }
    if key.len() < 8 {
        set_api_models(&weak, Vec::new());
        return;
    }
    let api = match build_api_settings(provider_index, &base_url, "") {
        Ok(api) => api,
        Err(_) => {
            set_api_models(&weak, Vec::new());
            return;
        }
    };
    let mut cfg = ApiConfig::new(api.provider, key, "model")
        .with_command_hook(Arc::clone(&state.api_command_hook));
    if let Some(url) = api.base_url {
        cfg = cfg.with_base_url(url);
    }
    match list_models(cfg).await {
        Ok(models) => {
            let n = models.len();
            set_api_models(&weak, models);
            set_api_status(
                &weak,
                format!("Found {n} models. The fastest is selected."),
                false,
            );
        }
        Err(err) => {
            set_api_models(&weak, Vec::new());
            set_api_status(&weak, format!("Could not load models: {err}"), false);
        }
    }
}

fn set_api_models(weak: &Weak<MainWindow>, models: Vec<String>) {
    let weak = weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            let items: Vec<slint::SharedString> = models.into_iter().map(Into::into).collect();
            win.set_api_models(slint::ModelRc::new(slint::VecModel::from(items)));
            win.set_api_model_index(0);
        }
    });
}

/// Tests the typed key without saving it anywhere.
pub async fn handle_test_api(
    state: Arc<AppState>,
    weak: Weak<MainWindow>,
    provider_index: i32,
    base_url: String,
    api_key: String,
    model: String,
) {
    use handcraft_core::inference::{ApiConfig, ApiInferenceEngine};
    if api_key.trim().is_empty() {
        set_api_status(&weak, "Enter an API key to test.".to_string(), false);
        return;
    }
    let api = match build_api_settings(provider_index, &base_url, &model) {
        Ok(api) => api,
        Err(msg) => {
            set_api_status(&weak, msg.to_string(), false);
            return;
        }
    };
    set_api_status(&weak, "Testing…".to_string(), false);
    let mut cfg = ApiConfig::new(api.provider, api_key.trim(), api.model)
        .with_command_hook(Arc::clone(&state.api_command_hook));
    if let Some(url) = api.base_url {
        cfg = cfg.with_base_url(url);
    }
    let result = ApiInferenceEngine::new(cfg).test_connection().await;
    let text = match result {
        Ok(_) => "The key works.".to_string(),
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
    use handcraft_core::inference::{ApiConfig, ApiInferenceEngine};
    if api_key.trim().is_empty() {
        set_api_status(&weak, "Enter an API key.".to_string(), false);
        return;
    }
    let api = match build_api_settings(provider_index, &base_url, &model) {
        Ok(api) => api,
        Err(msg) => {
            set_api_status(&weak, msg.to_string(), false);
            return;
        }
    };
    set_api_status(&weak, "Checking the key…".to_string(), false);
    let mut cfg = ApiConfig::new(api.provider, api_key.trim(), api.model.clone())
        .with_command_hook(Arc::clone(&state.api_command_hook));
    if let Some(url) = api.base_url.clone() {
        cfg = cfg.with_base_url(url);
    }
    if let Err(err) = ApiInferenceEngine::new(cfg).test_connection().await {
        set_api_status(&weak, format!("Not connected: {err}"), false);
        return;
    }
    if let Err(err) = state.engine_cfg.save_api(&api, api_key.trim()) {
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
    push_api_state(&state, &weak);
    // The key now lives in the vault; drop it from the text box.
    set_api_status(
        &weak,
        match state.engine_cfg.api_settings() {
            Ok(Some(a)) => format!(
                "Connected: {}. Local model unloaded. Text you fix is sent to this provider.",
                a.provider.display_name()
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
