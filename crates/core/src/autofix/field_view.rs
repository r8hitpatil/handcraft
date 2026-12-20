//! Per-burst field snapshot cache (L2) and negative capability memory.

use std::time::{Duration, Instant};

use crate::bridge::FieldSnapshot;

/// How long to skip the 3-attempt UIA retry loop after a field-unsupported failure.
pub const NEGATIVE_MEMORY_TTL: Duration = Duration::from_secs(30);

/// Caches the most recent [`FieldSnapshot`] for a controller `generation` and remembers
/// recent unsupported targets so we do not burn 440 ms retrying on them.
#[derive(Debug, Default)]
pub struct FieldView {
    cached: Option<(u64, FieldSnapshot)>,
    last_process: Option<String>,
    unsupported_until: Option<Instant>,
}

impl FieldView {
    /// Returns the cached snapshot if it was captured at `generation`.
    pub fn get(&self, generation: u64) -> Option<FieldSnapshot> {
        self.cached
            .as_ref()
            .filter(|(g, _)| *g == generation)
            .map(|(_, snap)| snap.clone())
    }

    /// Stores `snapshot` for `generation`, clearing negative memory if the process changed.
    pub fn set(&mut self, generation: u64, snapshot: FieldSnapshot) {
        if self
            .last_process
            .as_deref()
            .is_some_and(|prev| !prev.eq_ignore_ascii_case(&snapshot.process_name))
        {
            self.unsupported_until = None;
        }
        self.last_process = Some(snapshot.process_name.clone());
        self.cached = Some((generation, snapshot));
    }

    /// Drops any cached snapshot (called on activity, our own paste, or focus change).
    pub fn invalidate(&mut self) {
        self.cached = None;
    }

    /// Returns `true` if a recent unsupported-target failure means retries should be skipped.
    pub fn should_skip_retries(&self, now: Instant) -> bool {
        self.unsupported_until.is_some_and(|until| now < until)
    }

    /// Records an unsupported-target failure for [`NEGATIVE_MEMORY_TTL`].
    pub fn record_unsupported(&mut self, now: Instant) {
        self.unsupported_until = Some(now + NEGATIVE_MEMORY_TTL);
    }

    /// Clears negative capability memory after a successful snapshot.
    pub fn clear_unsupported(&mut self) {
        self.unsupported_until = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{CaptureTarget, SnapshotScope};
    use crate::text::UserText;

    fn snap(proc_name: &str, text: &str) -> FieldSnapshot {
        FieldSnapshot {
            target: CaptureTarget {
                window_id: 1,
                process_id: 1,
                element_runtime_id: None,
                selected_all: false,
            },
            process_name: proc_name.to_string(),
            paragraph: UserText::new(text.to_string()),
            caret_utf16: text.encode_utf16().count(),
            anchor: None,
            read_only: false,
            can_replace_range: true,
            scope: SnapshotScope::Paragraph,
        }
    }

    #[test]
    fn caches_per_generation_and_invalidates() {
        let mut fv = FieldView::default();
        fv.set(1, snap("notepad.exe", "Hello."));
        assert!(fv.get(1).is_some());
        assert!(fv.get(2).is_none());

        fv.invalidate();
        assert!(fv.get(1).is_none());
    }

    #[test]
    fn negative_memory_expires_and_clears_on_process_change() {
        let mut fv = FieldView::default();
        let t0 = Instant::now();
        fv.set(1, snap("notepad.exe", "Hello."));
        fv.record_unsupported(t0);
        assert!(fv.should_skip_retries(t0 + Duration::from_secs(10)));
        assert!(!fv.should_skip_retries(t0 + Duration::from_secs(31)));

        fv.record_unsupported(t0);
        fv.set(2, snap("winword.exe", "World."));
        assert!(!fv.should_skip_retries(t0 + Duration::from_secs(10)));
    }
}
