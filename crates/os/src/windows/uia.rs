//! Windows UI Automation helpers running on the dedicated `hc-bridge` thread.

use handcraft_core::bridge::{BridgeError, ScreenRect};
use uiautomation::patterns::{UITextPattern, UIValuePattern};
use uiautomation::types::{TextPatternRangeEndpoint, TextUnit};
use uiautomation::{UIAutomation, UIElement};

/// Result of inspecting the currently focused element via UI Automation.
pub struct UiaFocusInfo {
    /// Selected text if `TextPattern` returned a non-empty selection.
    pub selected_text: Option<String>,
    /// Caret or enclosing bounding rectangle in physical pixels.
    pub anchor: Option<ScreenRect>,
    /// Whether the control appears read-only.
    pub read_only: bool,
    /// UIA runtime ID of the focused element, if available.
    pub runtime_id: Option<Vec<i32>>,
}

/// Creates a `UIAutomation` instance on the current MTA thread.
pub fn init_uiautomation() -> Result<UIAutomation, BridgeError> {
    UIAutomation::new_direct().map_err(|e| BridgeError::Os(format!("UIAutomation init: {e}")))
}

/// Queries the focused element for password status, selection text, anchor rect, read-only, and runtime ID.
pub fn inspect_focused(uia: &UIAutomation) -> Result<UiaFocusInfo, BridgeError> {
    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;

    if element.is_password().unwrap_or(false) {
        return Err(BridgeError::PasswordField);
    }

    let runtime_id = element.get_runtime_id().ok();
    let read_only = detect_read_only(uia, &element);

    let (selected_text, mut anchor) = match element.get_pattern::<UITextPattern>() {
        Ok(text_pat) => extract_text_selection(&text_pat),
        Err(_) => (None, None),
    };

    if anchor.is_none() {
        anchor = element_rect(&element);
    }

    Ok(UiaFocusInfo {
        selected_text,
        anchor,
        read_only,
        runtime_id,
    })
}

/// Checks whether the currently focused element still has `expected_runtime_id`.
pub fn focused_runtime_id_matches(uia: &UIAutomation, expected_runtime_id: &[i32]) -> bool {
    let Ok(element) = uia.get_focused_element() else {
        return false;
    };
    let Ok(actual) = element.get_runtime_id() else {
        return false;
    };
    actual == expected_runtime_id
}

fn extract_text_selection(text_pat: &UITextPattern) -> (Option<String>, Option<ScreenRect>) {
    let Ok(ranges) = text_pat.get_selection() else {
        return (None, None);
    };
    if ranges.is_empty() {
        return (None, None);
    }

    let mut combined = String::new();
    let mut anchor = None;
    for range in &ranges {
        if anchor.is_none()
            && let Ok(enclosing) = range.get_enclosing_element()
        {
            anchor = element_rect(&enclosing);
        }
        if let Ok(piece) = range.get_text(-1) {
            combined.push_str(&piece);
        }
    }

    let selected = if combined.is_empty() {
        None
    } else {
        Some(combined)
    };
    (selected, anchor)
}

fn element_rect(element: &UIElement) -> Option<ScreenRect> {
    let rect = element.get_bounding_rectangle().ok()?;
    let width = rect.get_width();
    let height = rect.get_height();
    if width <= 0 && height <= 0 {
        return None;
    }
    Some(ScreenRect {
        x: rect.get_left(),
        y: rect.get_top(),
        width: width.max(1),
        height: height.max(1),
    })
}

fn detect_read_only(_uia: &UIAutomation, element: &UIElement) -> bool {
    if let Ok(val_pat) = element.get_pattern::<UIValuePattern>()
        && let Ok(ro) = val_pat.is_readonly()
    {
        return ro;
    }

    false
}

/// Longest paragraph auto mode reads, in UTF-16 units.
const MAX_PARAGRAPH_UNITS: i32 = 4_000;

/// Longest document auto mode reads before falling back to the caret paragraph, in UTF-16 units.
const MAX_DOCUMENT_UNITS: i32 = 6_000;

/// The paragraph around the caret, read through UI Automation only.
pub struct ParagraphInfo {
    /// Paragraph text.
    pub paragraph: String,
    /// Caret offset inside the paragraph, UTF-16 code units.
    pub caret_utf16: usize,
    /// Control rectangle in physical pixels.
    pub anchor: Option<ScreenRect>,
    /// Whether the control looks read-only.
    pub read_only: bool,
    /// UIA runtime id of the focused element.
    pub runtime_id: Option<Vec<i32>>,
}

fn caret_paragraph(
    text_pat: &UITextPattern,
) -> Result<(uiautomation::patterns::UITextRange, String), BridgeError> {
    let sel = text_pat
        .get_selection()
        .map_err(|e| BridgeError::Os(format!("get_selection: {e}")))?;
    let range = sel.into_iter().next().ok_or(BridgeError::NoFocusedText)?;
    // A real selection means the person is working on it; auto mode stays out.
    let selected = range.get_text(1).unwrap_or_default();
    if !selected.is_empty() {
        return Err(BridgeError::NoFocusedText);
    }
    range
        .expand_to_enclosing_unit(TextUnit::Paragraph)
        .map_err(|e| BridgeError::Os(format!("expand paragraph: {e}")))?;
    let text = range
        .get_text(MAX_PARAGRAPH_UNITS)
        .map_err(|e| BridgeError::Os(format!("paragraph text: {e}")))?;
    if text.encode_utf16().count() >= MAX_PARAGRAPH_UNITS as usize {
        return Err(BridgeError::UnsupportedTarget("long paragraph".to_string()));
    }
    Ok((range, text))
}

/// Reads the paragraph and caret offset of the focused text control without touching the
/// clipboard or sending keys.
pub fn snapshot_paragraph(uia: &UIAutomation) -> Result<ParagraphInfo, BridgeError> {
    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;
    if element.is_password().unwrap_or(false) {
        return Err(BridgeError::PasswordField);
    }
    let text_pat = element
        .get_pattern::<UITextPattern>()
        .map_err(|_| BridgeError::UnsupportedTarget("no text pattern".to_string()))?;

    let (para, text) = caret_paragraph(&text_pat)?;

    // A second range that runs from the paragraph start to the caret gives the offset.
    let sel = text_pat
        .get_selection()
        .map_err(|e| BridgeError::Os(format!("get_selection: {e}")))?;
    let pre = sel.into_iter().next().ok_or(BridgeError::NoFocusedText)?;
    pre.move_endpoint_by_range(
        TextPatternRangeEndpoint::Start,
        &para,
        TextPatternRangeEndpoint::Start,
    )
    .map_err(|e| BridgeError::Os(format!("caret offset: {e}")))?;
    let before = pre
        .get_text(MAX_PARAGRAPH_UNITS)
        .map_err(|e| BridgeError::Os(format!("caret text: {e}")))?;

    Ok(ParagraphInfo {
        paragraph: text,
        caret_utf16: before.encode_utf16().count(),
        anchor: element_rect(&element),
        read_only: detect_read_only(uia, &element),
        runtime_id: element.get_runtime_id().ok(),
    })
}

/// Selects `start..end` (UTF-16 offsets of the paragraph at the caret) after checking that the
/// paragraph is still `expected_paragraph` and the selected text is `expected_text`.
pub fn select_in_paragraph(
    uia: &UIAutomation,
    expected_paragraph: &str,
    start: usize,
    end: usize,
    expected_text: &str,
) -> Result<(), BridgeError> {
    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;
    let text_pat = element
        .get_pattern::<UITextPattern>()
        .map_err(|_| BridgeError::UnsupportedTarget("no text pattern".to_string()))?;
    let (para, text) = caret_paragraph(&text_pat)?;
    if text != expected_paragraph {
        return Err(BridgeError::Stale);
    }

    let sel = text_pat
        .get_selection()
        .map_err(|e| BridgeError::Os(format!("get_selection: {e}")))?;
    let target = sel.into_iter().next().ok_or(BridgeError::NoFocusedText)?;
    // Collapse the range to the paragraph start, then grow it to the wanted span.
    let os = |e: uiautomation::Error| BridgeError::Os(format!("select range: {e}"));
    target
        .move_endpoint_by_range(
            TextPatternRangeEndpoint::Start,
            &para,
            TextPatternRangeEndpoint::Start,
        )
        .map_err(os)?;
    target
        .move_endpoint_by_range(
            TextPatternRangeEndpoint::End,
            &para,
            TextPatternRangeEndpoint::Start,
        )
        .map_err(os)?;
    let to_i32 = |n: usize| i32::try_from(n).map_err(|_| BridgeError::Stale);
    let moved_end = target
        .move_endpoint_by_unit(
            TextPatternRangeEndpoint::End,
            TextUnit::Character,
            to_i32(end)?,
        )
        .map_err(os)?;
    let moved_start = target
        .move_endpoint_by_unit(
            TextPatternRangeEndpoint::Start,
            TextUnit::Character,
            to_i32(start)?,
        )
        .map_err(os)?;
    if moved_end != to_i32(end)? || moved_start != to_i32(start)? {
        return Err(BridgeError::Stale);
    }
    let selected = target.get_text(-1).map_err(os)?;
    if selected != expected_text {
        return Err(BridgeError::Stale);
    }
    target.select().map_err(os)?;
    Ok(())
}

/// Reads the whole document and caret offset of the focused text control, falling back to
/// [`snapshot_paragraph`] when the document exceeds [`MAX_DOCUMENT_UNITS`].
pub fn snapshot_document(uia: &UIAutomation) -> Result<ParagraphInfo, BridgeError> {
    let (info, _) = snapshot_document_with_scope(uia)?;
    Ok(info)
}

/// Same as [`snapshot_document`], also returning whether the document or paragraph fallback was used.
pub fn snapshot_document_with_scope(
    uia: &UIAutomation,
) -> Result<(ParagraphInfo, handcraft_core::bridge::SnapshotScope), BridgeError> {
    use handcraft_core::bridge::SnapshotScope;

    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;
    if element.is_password().unwrap_or(false) {
        return Err(BridgeError::PasswordField);
    }
    let text_pat = element
        .get_pattern::<UITextPattern>()
        .map_err(|_| BridgeError::UnsupportedTarget("no text pattern".to_string()))?;

    let sel = text_pat
        .get_selection()
        .map_err(|e| BridgeError::Os(format!("get_selection: {e}")))?;
    let pre = sel.into_iter().next().ok_or(BridgeError::NoFocusedText)?;
    let selected = pre.get_text(1).unwrap_or_default();
    if !selected.is_empty() {
        return Err(BridgeError::NoFocusedText);
    }

    let doc_range = text_pat
        .get_document_range()
        .map_err(|e| BridgeError::Os(format!("get_document_range: {e}")))?;
    let text = doc_range
        .get_text(MAX_DOCUMENT_UNITS)
        .map_err(|e| BridgeError::Os(format!("document text: {e}")))?;
    if text.encode_utf16().count() >= MAX_DOCUMENT_UNITS as usize {
        return Ok((snapshot_paragraph(uia)?, SnapshotScope::Paragraph));
    }

    pre.move_endpoint_by_range(
        TextPatternRangeEndpoint::Start,
        &doc_range,
        TextPatternRangeEndpoint::Start,
    )
    .map_err(|e| BridgeError::Os(format!("caret offset: {e}")))?;
    let before = pre
        .get_text(MAX_DOCUMENT_UNITS)
        .map_err(|e| BridgeError::Os(format!("caret text: {e}")))?;

    Ok((
        ParagraphInfo {
            paragraph: text,
            caret_utf16: before.encode_utf16().count(),
            anchor: element_rect(&element),
            read_only: detect_read_only(uia, &element),
            runtime_id: element.get_runtime_id().ok(),
        },
        SnapshotScope::Document,
    ))
}

/// Selects `start..end` (UTF-16 offsets of the document) after checking that the selected text
/// still equals `expected_text`.
pub fn select_in_document(
    uia: &UIAutomation,
    start: usize,
    end: usize,
    expected_text: &str,
) -> Result<(), BridgeError> {
    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;
    let text_pat = element
        .get_pattern::<UITextPattern>()
        .map_err(|_| BridgeError::UnsupportedTarget("no text pattern".to_string()))?;
    let doc_range = text_pat
        .get_document_range()
        .map_err(|e| BridgeError::Os(format!("get_document_range: {e}")))?;

    let sel = text_pat
        .get_selection()
        .map_err(|e| BridgeError::Os(format!("get_selection: {e}")))?;
    let target = sel.into_iter().next().ok_or(BridgeError::NoFocusedText)?;
    let os = |e: uiautomation::Error| BridgeError::Os(format!("select range: {e}"));
    target
        .move_endpoint_by_range(
            TextPatternRangeEndpoint::Start,
            &doc_range,
            TextPatternRangeEndpoint::Start,
        )
        .map_err(os)?;
    target
        .move_endpoint_by_range(
            TextPatternRangeEndpoint::End,
            &doc_range,
            TextPatternRangeEndpoint::Start,
        )
        .map_err(os)?;
    let to_i32 = |n: usize| i32::try_from(n).map_err(|_| BridgeError::Stale);
    let moved_end = target
        .move_endpoint_by_unit(
            TextPatternRangeEndpoint::End,
            TextUnit::Character,
            to_i32(end)?,
        )
        .map_err(os)?;
    let moved_start = target
        .move_endpoint_by_unit(
            TextPatternRangeEndpoint::Start,
            TextUnit::Character,
            to_i32(start)?,
        )
        .map_err(os)?;
    if moved_end != to_i32(end)? || moved_start != to_i32(start)? {
        return Err(BridgeError::Stale);
    }
    let selected = target.get_text(-1).map_err(os)?;
    if selected != expected_text {
        return Err(BridgeError::Stale);
    }
    target.select().map_err(os)?;
    Ok(())
}

/// Returns the screen bounding rectangle (last line rect) for each `(start, end)` UTF-16 range
/// in the focused document, without changing the selection.
pub fn word_rects(
    uia: &UIAutomation,
    ranges: &[(usize, usize)],
) -> Result<Vec<ScreenRect>, BridgeError> {
    if ranges.is_empty() {
        return Ok(Vec::new());
    }
    let element = uia
        .get_focused_element()
        .map_err(|e| BridgeError::Os(format!("get_focused_element: {e}")))?;
    let text_pat = element
        .get_pattern::<UITextPattern>()
        .map_err(|_| BridgeError::UnsupportedTarget("no text pattern".to_string()))?;
    let doc_range = text_pat
        .get_document_range()
        .map_err(|e| BridgeError::Os(format!("get_document_range: {e}")))?;
    let os = |e: uiautomation::Error| BridgeError::Os(format!("word_rects: {e}"));

    let mut out = Vec::with_capacity(ranges.len());
    for &(start, end) in ranges {
        let Ok(start_i32) = i32::try_from(start) else {
            continue;
        };
        let Ok(end_i32) = i32::try_from(end) else {
            continue;
        };
        let r = doc_range.clone();
        r.move_endpoint_by_range(
            TextPatternRangeEndpoint::End,
            &doc_range,
            TextPatternRangeEndpoint::Start,
        )
        .map_err(os)?;
        let moved_end = r
            .move_endpoint_by_unit(TextPatternRangeEndpoint::End, TextUnit::Character, end_i32)
            .map_err(os)?;
        let moved_start = r
            .move_endpoint_by_unit(
                TextPatternRangeEndpoint::Start,
                TextUnit::Character,
                start_i32,
            )
            .map_err(os)?;
        if moved_end != end_i32 || moved_start != start_i32 {
            continue;
        }
        if let Some(rect) = range_last_rect(&r) {
            out.push(rect);
        }
    }
    Ok(out)
}

/// Returns the bounding rectangle of the currently focused element without reading any text.
pub fn focus_rect(uia: &UIAutomation) -> Option<ScreenRect> {
    let element = uia.get_focused_element().ok()?;
    if element.is_password().unwrap_or(false) {
        return None;
    }
    element_rect(&element)
}

fn range_last_rect(r: &uiautomation::patterns::UITextRange) -> Option<ScreenRect> {
    use windows_sys::Win32::System::Com::SAFEARRAY;
    use windows_sys::Win32::System::Ole::{
        SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
        SafeArrayUnaccessData,
    };

    // SAFETY: `r.as_ref()` is a valid `IUIAutomationTextRange`; `GetBoundingRectangles` allocates a SAFEARRAY of `f64`.
    let sa = unsafe { r.as_ref().GetBoundingRectangles().ok()? };
    if sa.is_null() {
        return None;
    }
    let sa_sys = sa as *mut SAFEARRAY;
    let mut lbound = 0i32;
    let mut ubound = -1i32;
    // SAFETY: `sa_sys` is a valid 1-D SAFEARRAY returned by UIA.
    let ok_bounds = unsafe {
        SafeArrayGetLBound(sa_sys, 1, &mut lbound) == 0
            && SafeArrayGetUBound(sa_sys, 1, &mut ubound) == 0
    };
    let mut result = None;
    if ok_bounds && ubound >= lbound {
        let count = (ubound - lbound + 1) as usize;
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `sa_sys` is locked for reading via `SafeArrayAccessData` and unlocked below.
        if unsafe { SafeArrayAccessData(sa_sys, &mut ptr) } == 0 && !ptr.is_null() {
            // SAFETY: UIA `GetBoundingRectangles` returns `count` `f64` values `[left, top, width, height, ...]`.
            let coords = unsafe { std::slice::from_raw_parts(ptr as *const f64, count) };
            if coords.len() >= 4 {
                let last = (coords.len() / 4) * 4 - 4;
                let w = coords[last + 2].round() as i32;
                let h = coords[last + 3].round() as i32;
                if w > 0 && h > 0 {
                    result = Some(ScreenRect {
                        x: coords[last].round() as i32,
                        y: coords[last + 1].round() as i32,
                        width: w,
                        height: h,
                    });
                }
            }
            // SAFETY: balances `SafeArrayAccessData` above.
            unsafe {
                SafeArrayUnaccessData(sa_sys);
            }
        }
    }
    // SAFETY: frees the SAFEARRAY allocated by `GetBoundingRectangles`.
    unsafe {
        SafeArrayDestroy(sa_sys);
    }
    result
}
