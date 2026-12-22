//! Domain logic, traits, and storage for Handcraft.
//!
//! This crate is completely UI-free and contains no OS-specific code (`#[cfg(target_os)]`).

pub mod action;
pub mod assist;
pub mod autofix;
pub mod autostart;
pub mod bridge;
pub mod cache;
pub mod catalog;
pub mod constant;
pub mod db;
pub mod engine_config;
pub mod error;
pub mod fastpath;
pub mod hardware;
pub mod history;
pub mod hotkeys;
pub mod inference;
pub mod models;
pub mod prefs;
pub mod prompt;
pub mod secret_vault;
pub mod settings;
pub mod sound;
pub mod storage_cleaner;
pub mod text;

#[cfg(test)]
pub(crate) mod test_support;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Boxed `Send` future used by async trait methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cooperative cancellation flag shared across async tasks.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// Creates a new uncancelled flag.
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// Signals cancellation to all holders of this flag.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Returns `true` if cancellation has been signalled.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::CancelFlag;

    #[test]
    fn cancel_flag_starts_false_and_propagates_to_clones() {
        let flag = CancelFlag::new();
        let clone = flag.clone();
        assert!(!flag.is_cancelled());
        assert!(!clone.is_cancelled());

        flag.cancel();
        assert!(flag.is_cancelled());
        assert!(clone.is_cancelled());
    }
}
