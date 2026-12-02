//! Resident background service wiring: composite search provider, action dispatch pump,
//! settings pump, and preview pump.
//!
//! Keeps all search providers, `WindowCatalog` focus switching, built-in command execution,
//! index status probing, and `launch.toml` persistence composed off the UI thread so both
//! production startup and integration tests exercise the exact same resident pipeline.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use vane_core::actions::ActionRequest;
use vane_core::query::{Command, FileTerms, Intent, Revision, Scope, TargetId};
use vane_core::rank::{
    Candidate, ContentSummary, Kind, SOURCE_CAP, Section, Target, rank_candidates,
};
use vane_ui::l10n;
use vane_ui::panel::{PanelStatus, PreviewRequest};
use vane_ui::summon::{HostCommand, HostCommander, PanelUpdate, PanelUpdater};
use vane_ui::theme::SystemAccessibility;
use vane_ui::workbench::{WorkbenchCommand, WorkbenchUpdate};

use crate::catalog::{AppCatalog, SwitchError, WindowCatalog};
use crate::dispatch::{ActionDispatcher, DispatchError, DispatchOutcome};
use crate::local::content::{self, ContentQuery};
use crate::local::files::hits_to_items;
use crate::local::roots::{ApprovedRoots, SystemPlaceholderDetector};
use crate::local::{CoverageStatus, FileRouter};
use crate::preview::PreviewLoader;
use crate::search::{SearchCoordinator, SearchPatch, SearchProvider};
use crate::settings::{HotkeyRegistrar, ProviderToggles, SettingsController, SettingsEffects};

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

/// Background message delivered to the resident settings pump.
#[derive(Debug, Clone)]
pub enum SettingsMsg {
    /// Typed Settings Workbench command.
    Command(WorkbenchCommand),
    /// Built-in command: cycle System -> Light -> Dark theme and persist.
    CycleTheme,
    /// Built-in command: toggle Acrylic vs Matte backdrop and persist.
    ToggleGlass,
    /// Built-in command: toggle reduced motion and persist.
    ToggleMotion,
    /// Built-in command: probe/reconnect the background index service and release probe pipe.
    ReconnectIndex,
    /// Live operating-system accessibility broadcast update.
    Accessibility(SystemAccessibility),
}

/// Composite resident search provider unifying index/local files, `rg:` content,
/// installed apps, open windows, and implemented built-in commands under live toggles.
pub struct ResidentSearchProvider {
    file_router: Arc<FileRouter>,
    apps: Arc<AppCatalog>,
    windows: Arc<WindowCatalog>,
    toggles: Arc<RwLock<ProviderToggles>>,
    commands: Vec<Candidate>,
}

impl ResidentSearchProvider {
    /// Construct a composite resident provider sharing `file_router`, `apps`, `windows`, and live `toggles`.
    #[must_use]
    pub fn new(
        file_router: Arc<FileRouter>,
        apps: Arc<AppCatalog>,
        windows: Arc<WindowCatalog>,
        toggles: Arc<RwLock<ProviderToggles>>,
    ) -> Self {
        Self {
            file_router,
            apps,
            windows,
            toggles,
            commands: builtin_command_candidates(),
        }
    }

    fn current_toggles(&self) -> ProviderToggles {
        *self.toggles.read().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SearchProvider for ResidentSearchProvider {
    fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let toggles = self.current_toggles();
        match intent {
            Intent::Find { term, .. } => {
                let apps = if toggles.apps {
                    self.apps.find(term, SOURCE_CAP)
                } else {
                    Vec::new()
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                emit(SearchPatch::Apps(apps));

                let open_windows = if toggles.windows {
                    self.windows.find(term, SOURCE_CAP)
                } else {
                    Vec::new()
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                emit(SearchPatch::Windows(open_windows));

                let actions = rank_candidates(term, &self.commands, &[], SOURCE_CAP).actions;
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                emit(SearchPatch::Actions(actions));

                self.emit_files(term, toggles, cancel, emit);
            }
            Intent::Contents { pattern, regex } => {
                if !toggles.content {
                    emit(SearchPatch::Lines {
                        items: Vec::new(),
                        summary: ContentSummary {
                            hits: 0,
                            files_searched: 0,
                            truncated: false,
                        },
                    });
                    return;
                }
                let query = ContentQuery::parse(pattern, *regex);
                let reply = self.file_router.search_contents(&query, cancel);
                if reply.status == content::ContentStatus::Cancelled
                    || cancel.load(Ordering::Acquire)
                {
                    return;
                }
                emit(SearchPatch::Lines {
                    items: content::to_items(&reply.hits),
                    summary: reply.summary(),
                });
            }
            Intent::Browse | Intent::Calculate { .. } => {}
        }
    }
}

impl ResidentSearchProvider {
    fn emit_files(
        &self,
        term: &str,
        toggles: ProviderToggles,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(SearchPatch),
    ) {
        if !toggles.index && !toggles.files {
            emit(SearchPatch::Folders(Vec::new()));
            emit(SearchPatch::Files(Vec::new()));
            return;
        }
        let terms = FileTerms::parse(term);
        if terms.is_empty() {
            return;
        }
        let reply = self.file_router.search_files_with_toggles(
            &terms,
            toggles.index,
            toggles.files,
            cancel,
        );
        if reply.cancelled || cancel.load(Ordering::Acquire) {
            return;
        }
        let (folders, files) = hits_to_items(&reply.hits, &terms, SystemTime::now());
        emit(SearchPatch::Folders(folders));
        emit(SearchPatch::Files(files));
    }
}

/// Built-in commands surfaced in Vane search results.
///
/// Includes ONLY commands backed by real Wave 1 implementations (omits unimplemented
/// v0.2 system commands such as Lock screen and OS Settings so every shown command works).
#[must_use]
pub fn builtin_command_candidates() -> Vec<Candidate> {
    let entries = [
        (
            Command::CycleTheme,
            "Cycle Theme",
            "Switch between System, Light, and Dark themes",
            "theme dark light appearance",
        ),
        (
            Command::ToggleGlass,
            "Toggle Glass Backdrop",
            "Switch between Acrylic glass and Matte opaque surfaces",
            "backdrop acrylic matte opaque blur",
        ),
        (
            Command::ToggleMotion,
            "Toggle Reduce Motion",
            "Enable or disable entrance motion transitions",
            "motion animations reduce",
        ),
        (
            Command::ReconnectIndex,
            "Reconnect Index Service",
            "Probe and refresh connection to the local file index",
            "index service refresh status",
        ),
        (
            Command::RescanFiles,
            "Rescan Files and Catalogs",
            "Refresh local folder cache, installed apps, and open windows",
            "rescan refresh files apps windows",
        ),
        (
            Command::Quit,
            "Quit Vane",
            "Exit the resident Vane launcher cleanly",
            "exit close quit",
        ),
    ];

    entries
        .into_iter()
        .map(|(cmd, title, detail, keywords)| Candidate {
            id: TargetId::for_command(cmd),
            section: Section::Actions,
            kind: Kind::Action,
            title: title.to_owned(),
            detail: detail.to_owned(),
            keywords: keywords.to_owned(),
            badge: "Action".to_owned(),
            target: Target::Command(cmd),
        })
        .collect()
}

/// Resolve approved local search roots, defaulting to the user's home directory when empty.
#[must_use]
pub fn effective_roots(configured: &[PathBuf]) -> ApprovedRoots {
    if configured.is_empty() {
        ApprovedRoots::home()
    } else {
        ApprovedRoots::new(configured)
    }
}

/// Run the background action-dispatch pump until `rx` closes.
///
/// Sole clipboard writer and command executor: surfaces copy confirmations ONLY after
/// `DispatchOutcome::Copied`, routes all built-in commands exhaustively, and reports
/// dispatch errors visibly to the panel.
pub fn run_dispatch_pump(
    rx: mpsc::Receiver<ActionRequest>,
    dispatcher: ActionDispatcher,
    commander: HostCommander,
    updater: PanelUpdater,
    settings_tx: SyncSender<SettingsMsg>,
    on_rescan: Arc<dyn Fn() + Send + Sync>,
) {
    while let Ok(request) = rx.recv() {
        match dispatcher.dispatch(&request) {
            Ok(DispatchOutcome::Dismiss) => {
                let _ = commander.try_send(HostCommand::Dismiss);
            }
            Ok(DispatchOutcome::Copied { notice_l10n_key }) => {
                let _ = updater.try_send(PanelUpdate::Notice(l10n::text(notice_l10n_key)));
            }
            Ok(DispatchOutcome::Command(command)) => {
                handle_builtin_command(command, &commander, &updater, &settings_tx, &on_rescan);
            }
            Err(error) => {
                tracing::warn!(%error, action = ?request.action, "action dispatch failed");
                let _ = updater.try_send(PanelUpdate::Notice(localize_dispatch_error(&error)));
            }
        }
    }
}

fn handle_builtin_command(
    command: Command,
    commander: &HostCommander,
    updater: &PanelUpdater,
    settings_tx: &SyncSender<SettingsMsg>,
    on_rescan: &Arc<dyn Fn() + Send + Sync>,
) {
    match command {
        Command::Quit => {
            let _ = commander.try_send(HostCommand::Quit);
        }
        Command::CycleTheme => {
            let _ = settings_tx.try_send(SettingsMsg::CycleTheme);
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text("action-command-theme")));
        }
        Command::ToggleGlass => {
            let _ = settings_tx.try_send(SettingsMsg::ToggleGlass);
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text("action-command-glass")));
        }
        Command::ToggleMotion => {
            let _ = settings_tx.try_send(SettingsMsg::ToggleMotion);
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text("action-command-motion")));
        }
        Command::ReconnectIndex => {
            let _ = settings_tx.try_send(SettingsMsg::ReconnectIndex);
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text("action-command-reconnect")));
        }
        Command::RescanFiles => {
            on_rescan();
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text("action-command-rescan")));
        }
        Command::LockScreen | Command::SystemSettings => {
            let _ = updater.try_send(PanelUpdate::Notice(l10n::text(
                "action-command-unsupported",
            )));
        }
    }
}

/// Map a [`DispatchError`] into concise localized panel notice copy.
#[must_use]
pub fn localize_dispatch_error(error: &DispatchError) -> String {
    match error {
        DispatchError::Clipboard(_) => l10n::text("action-failed-clipboard"),
        DispatchError::WindowSwitch(
            SwitchError::WindowClosed { .. }
            | SwitchError::IdentityMismatch { .. }
            | SwitchError::ExpiredToken { .. }
            | SwitchError::UnknownTarget(_)
            | SwitchError::RestoreFailed { .. }
            | SwitchError::Focus(_),
        ) => l10n::text("action-failed-window-stale"),
        DispatchError::MissingTarget(_) => l10n::text("action-failed-missing-target"),
        DispatchError::Launch(_) => l10n::text("action-failed-launch"),
        DispatchError::OpenFailed { .. } => l10n::text("action-failed-open"),
        DispatchError::InvalidActionForTarget { .. }
        | DispatchError::MissingPath
        | DispatchError::InvalidPath(_)
        | DispatchError::UnsupportedPlatform => l10n::text("action-failed-generic"),
    }
}

/// Shared handles required by the resident settings pump.
pub struct SettingsPumpDeps {
    /// Shared file router probed on Workbench refresh and released immediately afterward.
    pub file_router: Arc<FileRouter>,
    /// Shared live provider toggle state read by [`ResidentSearchProvider`].
    pub toggles: Arc<RwLock<ProviderToggles>>,
    /// Channel notifying the search pump when toggles change.
    pub search_tx: SyncSender<SearchMsg>,
    /// Commander forwarding appearance/workbench updates to GPUI.
    pub commander: HostCommander,
    /// Panel updater forwarding status pill updates to GPUI.
    pub updater: PanelUpdater,
}

/// Run the background settings pump until `rx` closes.
pub fn run_settings_pump<R: HotkeyRegistrar>(
    mut controller: SettingsController,
    rx: mpsc::Receiver<SettingsMsg>,
    mut registrar: R,
    deps: SettingsPumpDeps,
) {
    while let Ok(msg) = rx.recv() {
        match msg {
            SettingsMsg::Command(cmd) => {
                let effects = controller.apply_command(cmd, &mut registrar);
                apply_settings_effects(&mut controller, effects, &deps);
            }
            SettingsMsg::CycleTheme => {
                let effects = controller.cycle_theme(&mut registrar);
                apply_settings_effects(&mut controller, effects, &deps);
            }
            SettingsMsg::ToggleGlass => {
                let effects = controller.toggle_glass(&mut registrar);
                apply_settings_effects(&mut controller, effects, &deps);
            }
            SettingsMsg::ToggleMotion => {
                let effects = controller.toggle_reduce_motion(&mut registrar);
                apply_settings_effects(&mut controller, effects, &deps);
            }
            SettingsMsg::ReconnectIndex => {
                let effects =
                    controller.apply_command(WorkbenchCommand::RefreshIndexStatus, &mut registrar);
                apply_settings_effects(&mut controller, effects, &deps);
            }
            SettingsMsg::Accessibility(a11y) => {
                let _ = controller.update_accessibility(a11y);
                let _ = deps
                    .commander
                    .try_send(HostCommand::AccessibilityChanged(a11y));
            }
        }
    }
}

fn apply_settings_effects(
    controller: &mut SettingsController,
    mut effects: SettingsEffects,
    deps: &SettingsPumpDeps,
) {
    if effects.providers_changed {
        let next = controller.settings().providers;
        *deps.toggles.write().unwrap_or_else(PoisonError::into_inner) = next;
        let _ = deps.search_tx.try_send(SearchMsg::SetToggles(next));
    }
    if effects.refresh_index {
        let coverage = deps.file_router.probe_status_and_release();
        let status = controller.update_coverage(&coverage);
        effects.snapshot.index_status = status;
        let _ = deps
            .updater
            .try_send(PanelUpdate::Status(coverage_to_panel_status(&coverage)));
    }
    if effects.appearance_changed {
        let _ = deps
            .commander
            .try_send(HostCommand::AppearanceChanged(effects.snapshot.appearance));
    }
    let _ = deps
        .commander
        .try_send(HostCommand::Workbench(WorkbenchUpdate::SyncSnapshot(
            effects.snapshot,
        )));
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

/// Run the background preview loader pump until `rx` closes.
pub fn run_preview_pump(rx: mpsc::Receiver<PreviewRequest>, updater: PanelUpdater) {
    let sink = Arc::new(move |reply| {
        let _ = updater.try_send(PanelUpdate::Preview(reply));
    });
    let Ok(mut loader) =
        PreviewLoader::with_options(Arc::new(SystemPlaceholderDetector), Some(sink))
    else {
        tracing::warn!("could not start background PreviewLoader");
        return;
    };
    while let Ok(first) = rx.recv() {
        let mut latest = first;
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        loader.handle_request(latest);
    }
}

/// Map `FileRouter` coverage into the search panel header pill state.
#[must_use]
pub const fn coverage_to_panel_status(coverage: &CoverageStatus) -> PanelStatus {
    match *coverage {
        CoverageStatus::Online {
            building: Some(percent),
            ..
        } => PanelStatus::IndexBuilding { percent },
        CoverageStatus::Online {
            files,
            building: None,
            ..
        } => PanelStatus::IndexReady { files },
        CoverageStatus::BusyTemporary
        | CoverageStatus::LocalFallbackOffline { .. }
        | CoverageStatus::LocalFallbackAccountUnavailable { .. }
        | CoverageStatus::LocalFallbackDegraded { .. } => PanelStatus::Offline,
    }
}
