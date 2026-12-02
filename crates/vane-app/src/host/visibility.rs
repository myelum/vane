//! Panel visibility hooks: connect summon/hide to the search pump and the working-set trimmer.
//!
//! A hide releases search state and arms one delayed trim; a summon disarms that trim first so
//! the warm panel pages are never re-faulted mid-show.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;

use super::trim::{TRIM_AFTER_HIDE, TRIM_AFTER_READY, WorkingSetTrimmer, trim_process_working_set};
use super::wiring::SearchMsg;

/// Callback shape shared by the hide and summon hooks.
pub type VisibilityCallback = Arc<dyn Fn() + Send + Sync>;

/// Hide and summon callbacks plus the trimmer they drive.
pub struct VisibilityHooks {
    /// Runs on every hide: release search state, then schedule the delayed trim.
    pub on_hide: VisibilityCallback,
    /// Runs on every summon: cancel the pending trim, then refresh slow catalogs.
    pub on_summon: VisibilityCallback,
    trimmer: Option<Arc<WorkingSetTrimmer>>,
}

impl VisibilityHooks {
    /// Build hooks that message the search pump on `search_tx` and drive a fresh trimmer.
    ///
    /// Continues untrimmed (with a warning) when the trimmer thread cannot spawn.
    #[must_use]
    pub fn new(search_tx: &SyncSender<SearchMsg>) -> Self {
        let trimmer = match WorkingSetTrimmer::spawn(trim_process_working_set) {
            Ok(trimmer) => Some(Arc::new(trimmer)),
            Err(error) => {
                tracing::warn!(%error, "working-set trimmer unavailable; hidden memory will not shrink");
                None
            }
        };
        let hide_tx = search_tx.clone();
        let hide_trimmer = trimmer.clone();
        let on_hide: VisibilityCallback = Arc::new(move || {
            let _ = hide_tx.try_send(SearchMsg::PanelHidden);
            if let Some(trimmer) = &hide_trimmer {
                trimmer.schedule(TRIM_AFTER_HIDE);
            }
        });
        let summon_tx = search_tx.clone();
        let summon_trimmer = trimmer.clone();
        let on_summon: VisibilityCallback = Arc::new(move || {
            if let Some(trimmer) = &summon_trimmer {
                trimmer.cancel();
            }
            let _ = summon_tx.try_send(SearchMsg::PanelSummoned);
        });
        Self {
            on_hide,
            on_summon,
            trimmer,
        }
    }

    /// Arm the single startup trim once the hidden resident window is ready and settled.
    pub fn schedule_ready_trim(&self) {
        if let Some(trimmer) = &self.trimmer {
            trimmer.schedule(TRIM_AFTER_READY);
        }
    }
}
