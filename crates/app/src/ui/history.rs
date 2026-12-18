//! UI handlers and view-model formatting for the `History` page.

use std::sync::Arc;

use handcraft_core::autofix::changed_word_ranges;
use slint::{ModelRc, VecModel, Weak};

use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};
use crate::{HistoryDiffToken, HistoryEntryItem, MainWindow};

/// Number of history entries displayed per page.
pub const HISTORY_PAGE_SIZE: usize = 50;

/// Loads one page of decrypted history entries plus overall usage and updates the UI.
pub async fn handle_load_history_page(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    page: usize,
) {
    let offset = u64::try_from(page).unwrap_or(0) * u64::try_from(HISTORY_PAGE_SIZE).unwrap_or(50);
    let limit = u64::try_from(HISTORY_PAGE_SIZE).unwrap_or(50) + 1;
    let history = Arc::clone(&state.history);

    let result = tokio::task::spawn_blocking(move || {
        let usage = history.usage()?;
        let rows = history.list_page(offset, limit)?;
        Ok::<_, handcraft_core::cache::CacheError>((usage, rows))
    })
    .await;

    let (usage, mut rows) = match result {
        Ok(Ok(data)) => data,
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to load history page");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "history page task panicked");
            return;
        }
    };

    let has_next = rows.len() > HISTORY_PAGE_SIZE;
    if has_next {
        rows.truncate(HISTORY_PAGE_SIZE);
    }

    let usage_text = format_usage(usage.entry_count, usage.payload_bytes);
    let page_i32 = i32::try_from(page).unwrap_or(0);
    let has_prev = page > 0;

    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = main_weak.upgrade() else {
            return;
        };
        let items: Vec<HistoryEntryItem> = rows
            .into_iter()
            .map(|row| {
                let (orig_ranges, fixed_ranges) = changed_word_ranges(&row.original, &row.fixed);
                let orig_lines = build_diff_lines(&row.original, &orig_ranges);
                let fixed_lines = build_diff_lines(&row.fixed, &fixed_ranges);
                let source_label = if row.source == "auto" {
                    "Auto"
                } else {
                    "Manual"
                };
                HistoryEntryItem {
                    id: i32::try_from(row.id).unwrap_or(0),
                    created_at: format_unix_timestamp(row.created_at).into(),
                    source: source_label.into(),
                    process_name: row.process_name.into(),
                    model_id: row.model_id.into(),
                    original_preview: row.original_preview.into(),
                    fixed_preview: row.fixed_preview.into(),
                    original_full: row.original.into(),
                    fixed_full: row.fixed.into(),
                    orig_lines,
                    fixed_lines,
                    changed_words: i32::try_from(row.changed_words).unwrap_or(0),
                    reverted: row.reverted,
                    marked: row.marked,
                }
            })
            .collect();
        let all_marked = !items.is_empty() && items.iter().all(|i| i.marked);
        win.set_history_usage_text(usage_text.into());
        win.set_history_page(page_i32);
        win.set_history_has_prev(has_prev);
        win.set_history_has_next(has_next);
        win.set_history_page_selected(all_marked);
        win.set_history_entries(ModelRc::new(VecModel::from(items)));
    });
}

/// Deletes a single history entry and reloads the current page.
pub async fn handle_delete_history_entry(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    id: i32,
    page: usize,
) {
    let history = Arc::clone(&state.history);
    let res = tokio::task::spawn_blocking(move || history.delete(i64::from(id))).await;
    match res {
        Ok(Ok(_)) => handle_load_history_page(state, main_weak, page).await,
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "delete history task panicked"),
    }
}

/// Updates the `marked` flag on a single history entry and refreshes the page.
pub async fn handle_set_history_marked(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    id: i32,
    marked: bool,
    page: usize,
) {
    let history = Arc::clone(&state.history);
    let res = tokio::task::spawn_blocking(move || history.set_marked(i64::from(id), marked)).await;
    match res {
        Ok(Ok(())) => handle_load_history_page(state, main_weak, page).await,
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "set history marked panicked"),
    }
}

/// Marks or unmarks every history entry currently shown on the active page.
pub async fn handle_select_history_page_marked(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    marked: bool,
    page: usize,
) {
    let offset = u64::try_from(page).unwrap_or(0) * u64::try_from(HISTORY_PAGE_SIZE).unwrap_or(50);
    let limit = u64::try_from(HISTORY_PAGE_SIZE).unwrap_or(50);
    let history = Arc::clone(&state.history);
    let res = tokio::task::spawn_blocking(move || {
        let rows = history.list_page(offset, limit)?;
        for row in rows {
            history.set_marked(row.id, marked)?;
        }
        Ok::<_, handcraft_core::cache::CacheError>(())
    })
    .await;
    match res {
        Ok(Ok(())) => handle_load_history_page(state, main_weak, page).await,
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "select history page panicked"),
    }
}

/// Deletes all marked history entries and reloads page 0.
pub async fn handle_delete_marked_history(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    page: usize,
) {
    let history = Arc::clone(&state.history);
    let res = tokio::task::spawn_blocking(move || history.delete_marked()).await;
    match res {
        Ok(Ok(count)) => {
            show_toast(
                &main_weak,
                format!("Deleted {count} marked history entries"),
                ToastKind::Success,
            );
            handle_load_history_page(state, main_weak, page).await;
        }
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "delete marked history panicked"),
    }
}

/// Clears all history entries and reloads page 0.
pub async fn handle_clear_all_history(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    let history = Arc::clone(&state.history);
    let res = tokio::task::spawn_blocking(move || history.clear()).await;
    match res {
        Ok(Ok(())) => {
            show_toast(&main_weak, "History cleared", ToastKind::Success);
            handle_load_history_page(state, main_weak, 0).await;
        }
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "clear history task panicked"),
    }
}

/// Copies a history text string to the system clipboard.
pub async fn handle_copy_history_text(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    text: String,
) {
    let bridge = Arc::clone(&state.bridge);
    let res = tokio::task::spawn_blocking(move || bridge.copy_to_clipboard(&text)).await;
    match res {
        Ok(Ok(())) => show_toast(&main_weak, "Copied to clipboard", ToastKind::Success),
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "copy history text panicked"),
    }
}

fn build_diff_lines(
    text: &str,
    changed_utf16: &[(usize, usize)],
) -> ModelRc<ModelRc<HistoryDiffToken>> {
    const MAX_LINE_CHARS: usize = 68;

    let mut tokens: Vec<(String, bool)> = Vec::new();
    let mut utf16_pos = 0usize;
    for part in text.split_inclusive(char::is_whitespace) {
        let len_utf16 = part.encode_utf16().count();
        let word_end_utf16 = part.trim_end().encode_utf16().count();
        let w_start = utf16_pos;
        let w_end = utf16_pos + word_end_utf16;
        let changed = w_end > w_start
            && changed_utf16
                .iter()
                .any(|&(cs, ce)| cs < w_end && ce > w_start);
        let word = part.trim_end().to_string();
        if !word.is_empty() {
            tokens.push((word, changed));
        }
        utf16_pos += len_utf16;
    }
    if tokens.is_empty() {
        tokens.push((text.to_string(), false));
    }

    let mut lines: Vec<ModelRc<HistoryDiffToken>> = Vec::new();
    let mut current_line: Vec<HistoryDiffToken> = Vec::new();
    let mut line_chars = 0usize;

    for (word, changed) in tokens {
        let w_len = word.chars().count();
        if !current_line.is_empty() && line_chars + 1 + w_len > MAX_LINE_CHARS {
            lines.push(ModelRc::new(VecModel::from(current_line)));
            current_line = Vec::new();
            line_chars = 0;
        }
        if !current_line.is_empty() {
            line_chars += 1;
        }
        line_chars += w_len;
        current_line.push(HistoryDiffToken {
            text: word.into(),
            changed,
        });
    }
    if !current_line.is_empty() {
        lines.push(ModelRc::new(VecModel::from(current_line)));
    }

    ModelRc::new(VecModel::from(lines))
}

fn format_usage(entry_count: u64, total_bytes: u64) -> String {
    let mb = total_bytes as f64 / (1024.0 * 1024.0);
    format!("{entry_count} entries · {mb:.1} MB")
}

fn format_unix_timestamp(secs: i64) -> String {
    if secs < 0 {
        return "1970-01-01 00:00".to_string();
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}
