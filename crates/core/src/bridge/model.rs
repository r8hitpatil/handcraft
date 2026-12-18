//! Types and trait for reading and replacing text in external applications.

use crate::text::UserText;

use super::error::BridgeError;

/// Rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    /// Left edge in physical pixels.
    pub x: i32,
    /// Top edge in physical pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: i32,
    /// Height in physical pixels.
    pub height: i32,
}

/// Mechanism used to read the text from the target control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMethod {
    /// Windows UI Automation `TextPattern`.
    Uia,
    /// Simulated Ctrl+C / Cmd+C via the clipboard.
    Clipboard,
    /// Linux AT-SPI accessibility bus.
    AtSpi,
    /// macOS Accessibility API.
    Ax,
}

/// Identifies the target control so replacement can restore focus and verify it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTarget {
    /// Native window handle (`HWND`, `NSWindow` number, or X11 window id).
    pub window_id: u64,
    /// Target process ID.
    pub process_id: u32,
    /// UIA runtime ID when available, used to verify the same control is focused.
    pub element_runtime_id: Option<Vec<i32>>,
    /// `true` when we selected the whole field ourselves via Ctrl+A.
    pub selected_all: bool,
}

/// Text captured from the focused external control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedText {
    /// The captured text, including any outer whitespace.
    pub text: UserText,
    /// Target metadata for later replacement.
    pub target: CaptureTarget,
    /// Caret or selection bounding rectangle in physical pixels.
    pub anchor: Option<ScreenRect>,
    /// How the text was captured.
    pub method: CaptureMethod,
    /// Whether the target control is read-only.
    pub read_only: bool,
}

/// Reason why replacement fell back to copying to the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyReason {
    /// Focus moved or the focused control changed before replacing.
    FocusChanged,
    /// The target window was closed before replacing.
    TargetClosed,
    /// The target control is read-only.
    ReadOnly,
    /// Direct replacement is unsupported on this platform/control.
    Unsupported,
}

/// Result of attempting to replace text in the target control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// Text was pasted into the target control.
    Replaced,
    /// Replacement was not possible; text was copied to the clipboard instead.
    CopiedToClipboard {
        /// Why direct replacement could not proceed.
        reason: CopyReason,
    },
}

/// Whether a [`FieldSnapshot`] was captured from the paragraph at the caret or the whole document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotScope {
    /// Only the paragraph containing the caret.
    Paragraph,
    /// The entire text control document.
    Document,
}

/// What the focused text control holds around the caret, read silently (no clipboard, no keys).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSnapshot {
    /// The control the snapshot came from.
    pub target: CaptureTarget,
    /// Lower-case executable name of the owning process (for example `notepad.exe`).
    pub process_name: String,
    /// Whether `paragraph` holds the whole document or only the caret paragraph.
    pub scope: SnapshotScope,
    /// The paragraph containing the caret.
    pub paragraph: UserText,
    /// Caret offset inside `paragraph`, counted in UTF-16 code units.
    pub caret_utf16: usize,
    /// Caret (or control) rectangle in physical pixels, for placing the overlay.
    pub anchor: Option<ScreenRect>,
    /// Whether the control is read-only.
    pub read_only: bool,
    /// Whether the control can select a sub-range, so a silent in-place replace is possible.
    pub can_replace_range: bool,
}

/// Blocking interface for reading and replacing text in the active application.
///
/// Implementations are `Send + Sync` (for example by owning a dedicated COM/OS thread)
/// and are called from `spawn_blocking` in the async runtime.
pub trait TextBridge: Send + Sync {
    /// Reads the selected text (or the whole field) from the focused control.
    fn capture(&self) -> Result<CapturedText, BridgeError>;

    /// Puts `replacement` in place of the captured text in the original control.
    fn replace(
        &self,
        target: &CaptureTarget,
        replacement: &str,
    ) -> Result<ReplaceOutcome, BridgeError>;

    /// Copies text to the clipboard (fallback when replace is impossible).
    fn copy_to_clipboard(&self, text: &str) -> Result<(), BridgeError>;

    /// Reads the paragraph around the caret without touching the clipboard or sending keys.
    ///
    /// Used by auto mode. Platforms without support return [`BridgeError::UnsupportedTarget`].
    fn snapshot_field(&self) -> Result<FieldSnapshot, BridgeError> {
        Err(BridgeError::UnsupportedTarget("auto mode".to_string()))
    }

    /// Replaces `expected` (found at `start_utf16..end_utf16` of the snapshot paragraph) with
    /// `replacement`. Fails with [`BridgeError::Stale`] if the field no longer matches.
    ///
    /// The edit is a paste, so the application's own undo (Ctrl+Z) restores it.
    fn replace_range(
        &self,
        snapshot: &FieldSnapshot,
        start_utf16: usize,
        end_utf16: usize,
        expected: &str,
        replacement: &str,
    ) -> Result<ReplaceOutcome, BridgeError> {
        let _ = (snapshot, start_utf16, end_utf16, expected, replacement);
        Err(BridgeError::UnsupportedTarget("auto mode".to_string()))
    }

    /// Presses the application's own undo (Ctrl+Z / Cmd+Z) in the focused control.
    fn undo_last_edit(&self) -> Result<(), BridgeError> {
        Err(BridgeError::UnsupportedTarget("undo".to_string()))
    }

    /// Milliseconds since the user's last keyboard or mouse input, if the platform can tell.
    fn idle_millis(&self) -> Option<u64> {
        None
    }

    /// Screen bounding rectangles for UTF-16 ranges `(start, end)` in the focused document.
    fn word_rects(&self, ranges: &[(usize, usize)]) -> Result<Vec<ScreenRect>, BridgeError> {
        let _ = ranges;
        Ok(vec![])
    }

    /// Bounding rectangle of the currently focused text control without reading text.
    fn focus_rect(&self) -> Option<ScreenRect> {
        None
    }
}
