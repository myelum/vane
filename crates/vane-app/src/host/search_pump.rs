//! Resident search pump: connects launcher query messages to the background `SearchCoordinator`
//! and streams composed results back to the panel without ever blocking the UI thread.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use vane_core::query::{Revision, Scope};
use vane_ui::summon::{PanelUpdate, PanelUpdater};

use crate::local::FileRouter;
use crate::search::{SearchCoordinator, SearchProvider};
use crate::settings::ProviderToggles;

const COORDINATOR_WAIT_SLICE: Duration = Duration::from_millis(25);

/// Background message delivered to the resident search pump.
#[derive(Debug, Clone)]
pub enum SearchMsg {
    /// Submit an edited query and scope from the launcher panel.
    Query {
        /// Active UI revision.
        revision: Revision,
        /// Raw query input text.
        raw: String,
        /// Selected scope strip filter.
        scope: Scope,
    },
    /// Apply updated provider enable/disable toggles live (including Calculator Off).
    SetToggles(ProviderToggles),
    /// Launcher panel hid; release any held shared index pipe immediately.
    PanelHidden,
}

/// Run the background search pump connecting `SearchMsg` to `SearchCoordinator`.
pub fn run_search_pump(
    rx: mpsc::Receiver<SearchMsg>,
    provider: Arc<dyn SearchProvider>,
    file_router: Arc<FileRouter>,
    initial_toggles: ProviderToggles,
    updater: PanelUpdater,
) {
    let Ok(mut coordinator) = SearchCoordinator::new(provider) else {
        tracing::warn!("could not start background SearchCoordinator");
        return;
    };
    coordinator.set_calculator_enabled(initial_toggles.calculator);

    let mut active_ui_revision = Revision(0);
    loop {
        while let Ok(msg) = rx.try_recv() {
            handle_search_msg(
                msg,
                &mut coordinator,
                &file_router,
                &mut active_ui_revision,
                &updater,
            );
        }
        if coordinator.wait_next(COORDINATOR_WAIT_SLICE) && active_ui_revision.0 > 0 {
            let _ = updater.try_send(PanelUpdate::Results {
                revision: active_ui_revision,
                results: coordinator.results().clone(),
            });
        }
        if !coordinator.is_settled() {
            continue;
        }
        let Ok(msg) = rx.recv() else {
            break;
        };
        handle_search_msg(
            msg,
            &mut coordinator,
            &file_router,
            &mut active_ui_revision,
            &updater,
        );
    }
}

fn handle_search_msg(
    msg: SearchMsg,
    coordinator: &mut SearchCoordinator,
    file_router: &FileRouter,
    active_ui_revision: &mut Revision,
    updater: &PanelUpdater,
) {
    match msg {
        SearchMsg::Query {
            revision,
            raw,
            scope,
        } => {
            *active_ui_revision = revision;
            let _ = coordinator.submit(&raw, scope);
        }
        SearchMsg::SetToggles(toggles) => {
            coordinator.set_calculator_enabled(toggles.calculator);
            coordinator.resubmit_active();
            if active_ui_revision.0 > 0 {
                let _ = updater.try_send(PanelUpdate::Results {
                    revision: *active_ui_revision,
                    results: coordinator.results().clone(),
                });
            }
        }
        SearchMsg::PanelHidden => {
            file_router.on_hide();
        }
    }
}
