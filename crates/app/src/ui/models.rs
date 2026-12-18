//! Models page and recommendation UI handlers.

use std::rc::Rc;
use std::sync::Arc;

use handcraft_core::hardware::{
    HardwareInfo, HardwareProfile, HardwareProfileStore, measure_memory_bandwidth_gbps,
    recommend_model,
};
use slint::{ModelRc, SharedString, VecModel, Weak};

use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};
use crate::{MainWindow, ModelRowItem};

/// Loads hardware info, recommendation, and model list into `MainWindow`.
pub async fn handle_load_models_page(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    let hw = load_or_probe_hardware(&state).await;
    let mem_bw_gbps = measure_bw_or_cached(&state).await;

    let installed = state.models.installed().unwrap_or_default();
    let active_id = state
        .models
        .active()
        .ok()
        .flatten()
        .map(|m| m.model_id)
        .unwrap_or_default();

    let rec = hw.as_ref().and_then(|info| {
        let approved: Vec<_> = state.catalog.approved().cloned().collect();
        let profile = HardwareProfile {
            ram_total_mb: info.total_ram_mb,
            cpu_cores: info.physical_cores,
            has_avx2: info.has_avx2,
            mem_bandwidth_gbps: mem_bw_gbps,
            measured_at: 0,
        };
        recommend_model(&approved, &profile, info.free_disk_bytes, &installed, &[])
    });

    let hw_summary = match (&hw, mem_bw_gbps) {
        (Some(info), bw) => {
            let gpu = info
                .gpu_name
                .as_deref()
                .map(|g| format!("GPU: {g} (not used by Handcraft yet)"))
                .unwrap_or_else(|| "GPU: none detected".to_string());
            format!(
                "{} GB RAM · {} cores · AVX2={} · {:.1} words/s · {} · {:.1} GB free",
                info.total_ram_mb / 1024,
                info.physical_cores,
                if info.has_avx2 { "yes" } else { "no" },
                bw * 0.75,
                gpu,
                info.free_disk_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            )
        }
        (None, _) => "Hardware probe unavailable on this platform.".to_string(),
    };

    let rec_id = rec.as_ref().map(|r| r.model_id.clone()).unwrap_or_default();
    let rec_reason = rec.as_ref().map(|r| r.reason.clone()).unwrap_or_default();
    let below_min = rec.as_ref().is_some_and(|r| r.below_minimum);

    let mut rows = Vec::new();
    for model in state.catalog.approved() {
        let inst = installed.iter().find(|m| m.model_id == model.id);
        let is_active = inst.is_some_and(|m| m.model_id == active_id);
        let (status_kind, status_text) = match inst {
            Some(_) if is_active => ("active", "Active"),
            Some(_) => ("installed", "Installed"),
            None => ("not-downloaded", "Not downloaded"),
        };
        rows.push(ModelRowItem {
            id: SharedString::from(model.id.as_str()),
            display_name: SharedString::from(model.display_name.as_str()),
            size_text: SharedString::from(format!(
                "{:.2} GB",
                model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            )),
            ram_text: SharedString::from(format!("{} MB RAM", model.ram_required_mb)),
            languages: SharedString::from(model.languages.as_str()),
            license_text: SharedString::from(model.license.name.as_str()),
            status_text: SharedString::from(status_text),
            status_kind: SharedString::from(status_kind),
            progress: 0.0,
            is_imported: false,
            is_active,
            is_recommended: model.id == rec_id,
        });
    }

    for inst in &installed {
        if state.catalog.by_id(&inst.model_id).is_some() {
            continue;
        }
        let is_active = inst.model_id == active_id;
        rows.push(ModelRowItem {
            id: SharedString::from(inst.model_id.as_str()),
            display_name: SharedString::from(inst.model_id.as_str()),
            size_text: SharedString::from(format!(
                "{:.2} GB",
                inst.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            )),
            ram_text: SharedString::from("Imported"),
            languages: SharedString::from("Local GGUF"),
            license_text: SharedString::from("Local"),
            status_text: SharedString::from(if is_active { "Active" } else { "Imported" }),
            status_kind: SharedString::from(if is_active { "active" } else { "imported" }),
            progress: 1.0,
            is_imported: true,
            is_active,
            is_recommended: false,
        });
    }

    let weak = main_weak.clone();
    // Intentionally ignore: UI may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        win.set_models_recommendation_reason(SharedString::from(rec_reason));
        win.set_models_recommended_id(SharedString::from(rec_id));
        win.set_models_below_minimum(below_min);
        win.set_models_hardware_summary(SharedString::from(hw_summary));
        let model: ModelRc<ModelRowItem> = Rc::new(VecModel::from(rows)).into();
        win.set_models_list(model);
    });
}

/// Runs the memory bandwidth speed test and refreshes the Models page.
pub async fn handle_run_speed_test(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    let weak = main_weak.clone();
    // Intentionally ignore: UI may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_models_speed_test_running(true);
        }
    });

    let bw = tokio::task::spawn_blocking(measure_memory_bandwidth_gbps)
        .await
        .unwrap_or(0.0);
    tracing::info!(mem_bw_gbps = bw, "speed test completed");

    let weak_done = main_weak.clone();
    // Intentionally ignore: UI may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_done.upgrade() {
            win.set_models_speed_test_running(false);
        }
    });

    handle_load_models_page(state, main_weak).await;
}

/// Starts or resumes downloading `model_id` from the catalog.
pub async fn handle_download_model(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    model_id: String,
) {
    let Some(model) = state.catalog.by_id(&model_id).cloned() else {
        show_toast(&main_weak, "Model not found in catalog.", ToastKind::Error);
        return;
    };

    let models = Arc::clone(&state.models);
    let dl_task = tokio::spawn(async move { models.download(&model).await });

    match dl_task.await {
        Ok(Ok(_)) => {
            show_toast(
                &main_weak,
                "Model downloaded and verified.",
                ToastKind::Success,
            );
        }
        Ok(Err(err)) => {
            tracing::warn!(model_id = %model_id, error = %err, "model download failed");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
        Err(err) => {
            tracing::error!(error = %err, "download task panicked");
        }
    }

    handle_load_models_page(state, main_weak).await;
}

/// Pauses an active download for `model_id`.
pub async fn handle_pause_download(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    model_id: String,
) {
    if let Err(err) = state.models.cancel_download(&model_id) {
        show_toast(&main_weak, err.to_string(), ToastKind::Error);
    }
    handle_load_models_page(state, main_weak).await;
}

/// Activates `model_id` (optionally prompting for override if slow/large).
pub async fn handle_use_model(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    model_id: String,
    _confirmed_override: bool,
) {
    if let Err(err) = state.models.set_active(&model_id) {
        // "Use recommended" on a model that is not installed yet: download it first.
        let missing = matches!(err, handcraft_core::models::ModelError::NotFound(_))
            && state.catalog.by_id(&model_id).is_some();
        if !missing {
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
            return;
        }
        show_toast(&main_weak, "Downloading the model first…", ToastKind::Info);
        handle_download_model(Arc::clone(&state), main_weak.clone(), model_id.clone()).await;
        if let Err(err) = state.models.set_active(&model_id) {
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
            return;
        }
    }

    if let Ok(Some(installed)) = state.models.active()
        && let Some(cfg) = state.model_config_for(&installed)
    {
        state.set_active_model_config(Some(cfg));
    }

    show_toast(&main_weak, "Active model updated.", ToastKind::Success);
    handle_load_models_page(state, main_weak).await;
}

/// Deletes or removes `model_id`.
pub async fn handle_delete_model(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    model_id: String,
) {
    match state.models.delete(&model_id).await {
        Ok(()) => {
            show_toast(&main_weak, "Model removed.", ToastKind::Info);
        }
        Err(err) => {
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
    }
    handle_load_models_page(state, main_weak).await;
}

/// Opens a native file dialog to import a local `.gguf` model.
pub async fn handle_import_gguf_dialog(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    let picked = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("GGUF models", &["gguf"])
            .pick_file()
    })
    .await
    .ok()
    .flatten();

    let Some(path) = picked else {
        return;
    };

    match state.models.import_local_gguf(&path) {
        Ok(installed) => {
            if let Err(err) = state.models.set_active(&installed.model_id) {
                show_toast(&main_weak, err.to_string(), ToastKind::Error);
            } else if let Some(cfg) = state.model_config_for(&installed) {
                state.set_active_model_config(Some(cfg));
                show_toast(
                    &main_weak,
                    "Imported and activated model.",
                    ToastKind::Success,
                );
            }
        }
        Err(err) => {
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
    }

    handle_load_models_page(state, main_weak).await;
}

async fn load_or_probe_hardware(state: &AppState) -> Option<HardwareInfo> {
    let probe = state.probe.as_ref()?.clone();
    let data_dir = state.data_dir.clone();
    let probed = tokio::task::spawn_blocking(move || probe.probe(&data_dir))
        .await
        .ok()?
        .ok()?;
    let store = HardwareProfileStore::new(Arc::clone(&state.db));
    let profile = HardwareProfile {
        ram_total_mb: probed.total_ram_mb,
        cpu_cores: probed.physical_cores,
        has_avx2: probed.has_avx2,
        mem_bandwidth_gbps: 0.0,
        measured_at: 0,
    };
    let _ = store.save(&profile);
    Some(probed)
}

async fn measure_bw_or_cached(state: &AppState) -> f64 {
    let store = HardwareProfileStore::new(Arc::clone(&state.db));
    if let Ok(Some(profile)) = store.load()
        && profile.mem_bandwidth_gbps > 0.0
    {
        return profile.mem_bandwidth_gbps;
    }
    tokio::task::spawn_blocking(measure_memory_bandwidth_gbps)
        .await
        .unwrap_or(20.0)
}

/// The recommended catalog model for this PC as `(model id, short label)`.
pub async fn recommended_model(state: &Arc<AppState>) -> Option<(String, String)> {
    let hw = load_or_probe_hardware(state).await?;
    let mem_bw_gbps = measure_bw_or_cached(state).await;
    let installed = state.models.installed().unwrap_or_default();
    let approved: Vec<_> = state.catalog.approved().cloned().collect();
    let profile = HardwareProfile {
        ram_total_mb: hw.total_ram_mb,
        cpu_cores: hw.physical_cores,
        has_avx2: hw.has_avx2,
        mem_bandwidth_gbps: mem_bw_gbps,
        measured_at: 0,
    };
    let rec = recommend_model(&approved, &profile, hw.free_disk_bytes, &installed, &[])?;
    let model = state.catalog.by_id(&rec.model_id)?;
    let label = format!(
        "{} · {:.1} GB download · {} MB RAM",
        model.display_name,
        model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        model.ram_required_mb
    );
    Some((rec.model_id, label))
}
