//! Cache page handlers (usage summary, paged listing, entry deletion, and clear all).

use std::rc::Rc;
use std::sync::Arc;

use slint::{VecModel, Weak};

use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};
use crate::{CacheEntryItem, MainWindow};

/// Number of cache entries displayed per page.
pub const CACHE_PAGE_SIZE: usize = 50;

/// Loads cache usage and one page of decrypted entries, pushing them to `MainWindow`.
pub async fn handle_load_cache_page(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    page: usize,
) {
    let usage = match state.cache.usage() {
        Ok(usage) => usage,
        Err(err) => {
            tracing::warn!(error = %err, "failed to query cache usage");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
            return;
        }
    };

    let offset = u64::try_from(page.saturating_mul(CACHE_PAGE_SIZE)).unwrap_or(u64::MAX);
    let limit = u64::try_from(CACHE_PAGE_SIZE).unwrap_or(50);

    let rows = match state.cache.list_page(offset, limit) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(page, error = %err, "failed to list cache page");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
            return;
        }
    };

    let usage_text = format_usage(usage.entry_count, usage.total_bytes);
    let has_prev = page > 0;
    let page_end = offset.saturating_add(limit);
    let has_next = usage.entry_count > page_end;

    let items: Vec<CacheEntryItem> = rows
        .into_iter()
        .map(|row| CacheEntryItem {
            id: i32::try_from(row.id).unwrap_or(i32::MAX),
            created_at: format_unix_timestamp(row.created_at).into(),
            action: format_action(&row.action).into(),
            model_id: row.model_id.into(),
            preview: row.preview_60.into(),
            marked: row.marked,
        })
        .collect();
    let all_marked = !items.is_empty() && items.iter().all(|i| i.marked);

    let weak = main_weak.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        win.set_cache_usage_text(usage_text.into());
        win.set_cache_entries(Rc::new(VecModel::from(items)).into());
        win.set_cache_page(i32::try_from(page).unwrap_or(i32::MAX));
        win.set_cache_has_prev(has_prev);
        win.set_cache_has_next(has_next);
        win.set_cache_page_selected(all_marked);
    });
}

/// Deletes a single cached entry by `id` and refreshes the current `page`.
pub async fn handle_delete_cache_entry(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    id: i64,
    page: usize,
) {
    match state.cache.delete(id) {
        Ok(deleted) => {
            tracing::info!(entry_id = id, deleted, "deleted cache entry");
            handle_load_cache_page(state, main_weak, page).await;
        }
        Err(err) => {
            tracing::warn!(entry_id = id, error = %err, "failed to delete cache entry");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
    }
}

/// Clears all cached entries, refreshes page 0, and shows a confirmation toast.
pub async fn handle_clear_all_cache(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    match state.cache.clear() {
        Ok(()) => {
            tracing::info!("cleared all cache entries");
            handle_load_cache_page(state, main_weak.clone(), 0).await;
            show_toast(&main_weak, "Cache cleared", ToastKind::Success);
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to clear cache");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
    }
}

/// Marks or unmarks a single cache entry and refreshes the page.
pub async fn handle_set_cache_marked(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    id: i64,
    marked: bool,
    page: usize,
) {
    let cache = Arc::clone(&state.cache);
    let res = tokio::task::spawn_blocking(move || cache.set_marked(id, marked)).await;
    match res {
        Ok(Ok(())) => handle_load_cache_page(state, main_weak, page).await,
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "set cache marked panicked"),
    }
}

/// Marks or unmarks all cache entries currently shown on `page`.
pub async fn handle_select_cache_page_marked(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    marked: bool,
    page: usize,
) {
    let offset = u64::try_from(page.saturating_mul(CACHE_PAGE_SIZE)).unwrap_or(u64::MAX);
    let limit = u64::try_from(CACHE_PAGE_SIZE).unwrap_or(50);
    let cache = Arc::clone(&state.cache);
    let res = tokio::task::spawn_blocking(move || {
        let rows = cache.list_page(offset, limit)?;
        for row in rows {
            cache.set_marked(row.id, marked)?;
        }
        Ok::<_, handcraft_core::cache::CacheError>(())
    })
    .await;
    match res {
        Ok(Ok(())) => handle_load_cache_page(state, main_weak, page).await,
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "select cache page panicked"),
    }
}

/// Deletes all marked cache entries and refreshes the current page.
pub async fn handle_delete_marked_cache(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    page: usize,
) {
    let cache = Arc::clone(&state.cache);
    let res = tokio::task::spawn_blocking(move || cache.delete_marked()).await;
    match res {
        Ok(Ok(count)) => {
            show_toast(
                &main_weak,
                format!("Deleted {count} marked cache entries"),
                ToastKind::Success,
            );
            handle_load_cache_page(state, main_weak, page).await;
        }
        Ok(Err(err)) => show_toast(&main_weak, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "delete marked cache panicked"),
    }
}

fn format_usage(entry_count: u64, total_bytes: u64) -> String {
    let entries = format_grouped_u64(entry_count);
    let mb = total_bytes as f64 / (1024.0 * 1024.0);
    format!("{entries} entries · {mb:.1} MB")
}

fn format_grouped_u64(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }

    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_action(action: &str) -> &str {
    match action {
        "fix" => "Fix",
        "rewrite" => "Rewrite",
        "improve_prompt" => "Improve prompt",
        other => other,
    }
}

fn format_unix_timestamp(secs: i64) -> String {
    if secs < 0 {
        return "1970-01-01 00:00".to_string();
    }

    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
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

#[cfg(test)]
mod tests {
    use super::{format_action, format_grouped_u64, format_unix_timestamp, format_usage};

    #[test]
    fn grouped_u64_formats_thousands() {
        assert_eq!(format_grouped_u64(0), "0");
        assert_eq!(format_grouped_u64(999), "999");
        assert_eq!(format_grouped_u64(1_234), "1,234");
        assert_eq!(format_grouped_u64(1_000_000), "1,000,000");
    }

    #[test]
    fn usage_formats_entries_and_mb() {
        assert_eq!(format_usage(1_234, 3_565_158), "1,234 entries · 3.4 MB");
        assert_eq!(format_usage(0, 0), "0 entries · 0.0 MB");
    }

    #[test]
    fn action_formats_known_variants() {
        assert_eq!(format_action("fix"), "Fix");
        assert_eq!(format_action("rewrite"), "Rewrite");
        assert_eq!(format_action("improve_prompt"), "Improve prompt");
        assert_eq!(format_action("custom"), "custom");
    }

    #[test]
    fn unix_timestamp_formats_utc_minutes() {
        assert_eq!(format_unix_timestamp(0), "1970-01-01 00:00");
        assert_eq!(format_unix_timestamp(1_700_000_000), "2023-11-14 22:13");
    }
}
