//! Resident search pump: connects launcher query messages to the background `SearchCoordinator`
//! and streams composed results back to the panel without ever blocking the UI thread.

use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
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
    /// Launcher panel was summoned; refresh slow-changing catalogs without blocking.
    PanelSummoned,
    /// A catalog published a fresh snapshot; re-run the open query so new rows appear.
    CatalogRefreshed,
}

/// Build the callback a catalog calls after publishing, nudging the search pump without blocking.
#[must_use]
pub fn catalog_refresh_notifier(tx: &SyncSender<SearchMsg>) -> Arc<dyn Fn() + Send + Sync> {
    let tx = tx.clone();
    Arc::new(move || {
        let _ = tx.try_send(SearchMsg::CatalogRefreshed);
    })
}

/// Mutable pump bookkeeping that decides when a result snapshot reaches the panel.
struct PumpState {
    /// Revision of the newest UI query; `0` while the panel holds no live query.
    active_ui_revision: Revision,
    /// `true` between a summon (or first query) and the next hide.
    panel_open: bool,
    /// A catalog refresh re-ran the query: show the new rows only once fully settled.
    hold_until_settled: bool,
}

impl PumpState {
    const fn new() -> Self {
        Self {
            active_ui_revision: Revision(0),
            panel_open: false,
            hold_until_settled: false,
        }
    }

    /// Whether the current coordinator state should be pushed to the open panel.
    fn should_push(&mut self, changed: bool, settled: bool) -> bool {
        if self.active_ui_revision.0 == 0 {
            return false;
        }
        if self.hold_until_settled {
            if settled {
                self.hold_until_settled = false;
                return true;
            }
            return false;
        }
        changed
    }
}

/// Handles the pump needs besides the coordinator.
struct PumpDeps {
    provider: Arc<dyn SearchProvider>,
    file_router: Arc<FileRouter>,
    updater: PanelUpdater,
}

/// Run the background search pump connecting `SearchMsg` to `SearchCoordinator`.
pub fn run_search_pump(
    rx: mpsc::Receiver<SearchMsg>,
    provider: Arc<dyn SearchProvider>,
    file_router: Arc<FileRouter>,
    initial_toggles: ProviderToggles,
    updater: PanelUpdater,
) {
    let Ok(mut coordinator) = SearchCoordinator::new(Arc::clone(&provider)) else {
        tracing::warn!("could not start background SearchCoordinator");
        return;
    };
    coordinator.set_calculator_enabled(initial_toggles.calculator);

    let deps = PumpDeps {
        provider,
        file_router,
        updater,
    };
    let mut state = PumpState::new();
    loop {
        while let Ok(msg) = rx.try_recv() {
            handle_search_msg(msg, &mut coordinator, &deps, &mut state);
        }
        let changed = coordinator.wait_next(COORDINATOR_WAIT_SLICE);
        if state.should_push(changed, coordinator.is_settled()) {
            push_found(&deps.updater, &state, &coordinator);
        }
        if !coordinator.is_settled() {
            continue;
        }
        let Ok(msg) = rx.recv() else {
            break;
        };
        handle_search_msg(msg, &mut coordinator, &deps, &mut state);
    }
}

fn push_found(updater: &PanelUpdater, state: &PumpState, coordinator: &SearchCoordinator) {
    let _ = updater.try_send(PanelUpdate::Found {
        revision: state.active_ui_revision,
        found: coordinator.found().clone(),
    });
}

fn handle_search_msg(
    msg: SearchMsg,
    coordinator: &mut SearchCoordinator,
    deps: &PumpDeps,
    state: &mut PumpState,
) {
    match msg {
        SearchMsg::Query {
            revision,
            raw,
            scope,
        } => {
            state.active_ui_revision = revision;
            state.panel_open = true;
            state.hold_until_settled = false;
            let _ = coordinator.submit(&raw, scope);
        }
        SearchMsg::SetToggles(toggles) => {
            coordinator.set_calculator_enabled(toggles.calculator);
            coordinator.resubmit_active();
            if state.active_ui_revision.0 > 0 {
                push_found(&deps.updater, state, coordinator);
            }
        }
        SearchMsg::PanelSummoned => {
            state.panel_open = true;
            deps.provider.on_summon();
        }
        SearchMsg::CatalogRefreshed => {
            if state.panel_open && state.active_ui_revision.0 > 0 {
                state.hold_until_settled = true;
                coordinator.resubmit_active();
            }
        }
        SearchMsg::PanelHidden => {
            coordinator.clear();
            *state = PumpState::new();
            deps.file_router.on_hide();
        }
    }
}
