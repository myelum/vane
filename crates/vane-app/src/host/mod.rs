//! Resident launcher host orchestration connecting `vane-ui` to OS windowing and search.
//!
//! Owns platform window hosts, background `SearchCoordinator` bridging (so the UI thread
//! never holds locks or blocks on search/calc), and optional non-blocking telemetry output.

pub mod focus;
#[cfg(windows)]
pub mod windows;

use std::io::{self, Write};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use vane_core::actions::ActionRequest;
use vane_core::query::{Command, Intent, Revision, Scope};
use vane_ui::panel::{
    ActionCallback, PanelStatus, PreviewRequest, PreviewRequestCallback, QueryCallback,
};
#[cfg(not(windows))]
use vane_ui::summon::{FocusOutcome, MonitorWorkArea, NativeWindowHandle, RectPx};
use vane_ui::summon::{
    HostCommand, HostCommander, PanelUpdate, PanelUpdater, ResidentConfig, WindowHost, run_resident,
};
use vane_ui::theme::{BackdropPreference, SystemAccessibility, ThemeChoice};
use vane_ui::workbench::{WorkbenchCommand, WorkbenchCommandCallback, WorkbenchUpdate};

use crate::dispatch::{ActionDispatcher, DispatchOutcome};
use crate::index::IndexClient;
use crate::local::roots::{ApprovedRoots, SystemPlaceholderDetector};
use crate::local::{FileRouter, LocalFiles};
use crate::preview::PreviewLoader;
use crate::search::{SearchCoordinator, SearchPatch, SearchProvider};
use crate::settings::{
    FallbackHotkeyRegistrar, HotkeyRegistrar, LaunchSettings, SettingsController, SettingsStore,
};

const ACTION_CHANNEL_CAPACITY: usize = 16;
const QUERY_CHANNEL_CAPACITY: usize = 16;
const PREVIEW_CHANNEL_CAPACITY: usize = 16;
const SETTINGS_CHANNEL_CAPACITY: usize = 16;
const TELEMETRY_CHANNEL_CAPACITY: usize = 64;
const COORDINATOR_WAIT_SLICE: Duration = Duration::from_millis(25);

/// Launch options for Vane's resident desktop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentOptions {
    /// Preferred light, dark, or system theme choice.
    pub theme: ThemeChoice,
    /// Preferred backdrop material (overridden to opaque matte when OS a11y requires it).
    pub backdrop: BackdropPreference,
    /// User opt-in to reduced motion.
    pub reduce_motion: bool,
    /// Emit structured `vane::telemetry` lines to stderr via a non-blocking background writer.
    pub trace_stderr: bool,
}

impl Default for ResidentOptions {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            backdrop: BackdropPreference::Acrylic,
            reduce_motion: false,
            trace_stderr: false,
        }
    }
}

/// Boot Vane's pre-created hidden frameless resident window hosting `Panel` + `SearchCoordinator`.
pub fn launch_resident(options: ResidentOptions) {
    let started_at = Instant::now();
    if options.trace_stderr {
        install_stderr_telemetry_subscriber();
    }

    let host = create_platform_host();
    let accessibility = host.system_accessibility();
    let controller = load_initial_settings(options, accessibility);
    let appearance = controller.appearance();
    let workbench_initial = controller.snapshot();
    let initial_hotkey = controller.settings().hotkey;

    let (query_tx, query_rx) = mpsc::sync_channel::<QueryRequest>(QUERY_CHANNEL_CAPACITY);
    let on_query: QueryCallback = Arc::new(move |revision, raw, scope, _intent| {
        let _ = query_tx.try_send(QueryRequest {
            revision,
            raw: raw.to_owned(),
            scope,
        });
    });

    let (preview_tx, preview_rx) = mpsc::sync_channel::<PreviewRequest>(PREVIEW_CHANNEL_CAPACITY);
    let on_preview_request: PreviewRequestCallback = Arc::new(move |request| {
        let _ = preview_tx.try_send(request);
    });

    let (action_tx, action_rx) = mpsc::sync_channel::<ActionRequest>(ACTION_CHANNEL_CAPACITY);
    let on_action: ActionCallback = Arc::new(move |request| {
        let _ = action_tx.try_send(request.clone());
    });

    let (settings_tx, settings_rx) = mpsc::sync_channel::<SettingsMsg>(SETTINGS_CHANNEL_CAPACITY);
    let wb_settings_tx = settings_tx.clone();
    let on_workbench_command: WorkbenchCommandCallback = Arc::new(move |command| {
        let _ = wb_settings_tx.try_send(SettingsMsg::Command(command));
    });

    let host_for_ready = Arc::clone(&host);
    let config = ResidentConfig {
        host,
        appearance,
        status: PanelStatus::Ready,
        on_query: Some(on_query),
        on_copy_answer: None,
        on_activate: None,
        on_action: Some(on_action),
        on_preview_request: Some(on_preview_request),
        workbench_initial: Some(workbench_initial),
        on_workbench_command: Some(on_workbench_command),
        on_ready: Some(Box::new(move |commander, updater, _handle| {
            let platform_registrar = start_platform_listeners(
                commander.clone(),
                host_for_ready,
                initial_hotkey,
                settings_tx,
            );
            start_settings_pump(
                controller,
                settings_rx,
                platform_registrar,
                commander.clone(),
                updater.clone(),
            );
            start_dispatch_pump(action_rx, commander, updater.clone());
            start_preview_pump(preview_rx, updater.clone());
            start_search_pump(query_rx, updater);
            let ready_us = started_at.elapsed().as_micros();
            tracing::info!(
                target: "vane::telemetry",
                startup_to_ready_us = ready_us,
                "resident_ready"
            );
        })),
    };

    run_resident(config);
}

fn load_initial_settings(
    options: ResidentOptions,
    accessibility: SystemAccessibility,
) -> SettingsController {
    match SettingsStore::default_path() {
        Some(path) => SettingsController::load(SettingsStore::new(path), accessibility),
        None => SettingsController::in_memory(
            LaunchSettings {
                theme: options.theme.into(),
                backdrop: options.backdrop.into(),
                reduce_motion: options.reduce_motion,
                ..LaunchSettings::default()
            },
            accessibility,
        ),
    }
}

enum SettingsMsg {
    Command(WorkbenchCommand),
    #[cfg(windows)]
    Accessibility(SystemAccessibility),
}

enum AppHotkeyRegistrar {
    #[cfg(windows)]
    Win32(windows::HotkeyThreadRegistrar),
    Fallback(FallbackHotkeyRegistrar),
}

impl HotkeyRegistrar for AppHotkeyRegistrar {
    fn register(
        &mut self,
        binding: crate::settings::HotkeyBinding,
    ) -> Result<crate::settings::HotkeyHandle, crate::settings::HotkeyRegError> {
        match self {
            #[cfg(windows)]
            Self::Win32(inner) => inner.register(binding),
            Self::Fallback(inner) => inner.register(binding),
        }
    }

    fn unregister(
        &mut self,
        handle: crate::settings::HotkeyHandle,
    ) -> Result<(), crate::settings::HotkeyRegError> {
        match self {
            #[cfg(windows)]
            Self::Win32(inner) => inner.unregister(handle),
            Self::Fallback(inner) => inner.unregister(handle),
        }
    }
}

struct PlatformRegistrar {
    registrar: AppHotkeyRegistrar,
    initial_slot: Option<(
        crate::settings::HotkeyBinding,
        crate::settings::HotkeyHandle,
    )>,
}

#[cfg(windows)]
fn create_platform_host() -> Arc<dyn WindowHost> {
    windows::WindowsHost::new()
}

#[cfg(not(windows))]
fn create_platform_host() -> Arc<dyn WindowHost> {
    Arc::new(FallbackHost)
}

#[cfg(windows)]
fn start_platform_listeners(
    commander: HostCommander,
    host: Arc<dyn WindowHost>,
    initial_hotkey: crate::settings::HotkeyBinding,
    settings_tx: SyncSender<SettingsMsg>,
) -> PlatformRegistrar {
    let tray_commander = commander.clone();
    let tray_settings_tx = settings_tx.clone();
    let tray_host = Arc::clone(&host);
    match crate::resident::WindowsTray::spawn_with_system_events(
        move |cmd| match cmd {
            crate::resident::TrayCommand::Settings => {
                let _ = tray_commander.try_send(HostCommand::OpenWorkbench);
            }
            other => {
                if let Some(host_cmd) = other.to_host_command(Instant::now()) {
                    let _ = tray_commander.try_send(host_cmd);
                }
            }
        },
        move || {
            let a11y = tray_host.system_accessibility();
            let _ = tray_settings_tx.try_send(SettingsMsg::Accessibility(a11y));
        },
    ) {
        Ok(tray) => {
            let _ = TRAY_HOST.set(tray);
        }
        Err(error) => {
            tracing::warn!(%error, "could not start system tray host");
        }
    }

    match windows::HotkeyListener::spawn_with_binding(commander, initial_hotkey) {
        Ok((listener, registrar, initial)) => {
            let _ = HOTKEY_LISTENER.set(listener);
            PlatformRegistrar {
                registrar: AppHotkeyRegistrar::Win32(registrar),
                initial_slot: initial.map(|slot| (slot.binding, slot.handle)),
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not start global hotkey listener");
            PlatformRegistrar {
                registrar: AppHotkeyRegistrar::Fallback(FallbackHotkeyRegistrar::default()),
                initial_slot: None,
            }
        }
    }
}

#[cfg(windows)]
static HOTKEY_LISTENER: OnceLock<windows::HotkeyListener> = OnceLock::new();

#[cfg(windows)]
static TRAY_HOST: OnceLock<crate::resident::WindowsTray> = OnceLock::new();

#[cfg(not(windows))]
fn start_platform_listeners(
    _commander: HostCommander,
    _host: Arc<dyn WindowHost>,
    _initial_hotkey: crate::settings::HotkeyBinding,
    _settings_tx: SyncSender<SettingsMsg>,
) -> PlatformRegistrar {
    PlatformRegistrar {
        registrar: AppHotkeyRegistrar::Fallback(FallbackHotkeyRegistrar::default()),
        initial_slot: None,
    }
}

fn start_settings_pump(
    mut controller: SettingsController,
    rx: mpsc::Receiver<SettingsMsg>,
    platform: PlatformRegistrar,
    commander: HostCommander,
    updater: PanelUpdater,
) {
    if let Some((binding, handle)) = platform.initial_slot {
        controller.attach_active_hotkey(binding, handle);
        let _ = commander.try_send(HostCommand::Workbench(WorkbenchUpdate::SyncSnapshot(
            controller.snapshot(),
        )));
    }
    let builder = thread::Builder::new().name("vane-settings".to_owned());
    let spawned = builder.spawn(move || {
        run_settings_pump(controller, rx, platform.registrar, commander, updater);
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn settings pump thread");
    }
}

fn run_settings_pump(
    mut controller: SettingsController,
    rx: mpsc::Receiver<SettingsMsg>,
    mut registrar: AppHotkeyRegistrar,
    commander: HostCommander,
    updater: PanelUpdater,
) {
    let index = IndexClient::service();
    let local = LocalFiles::new(ApprovedRoots::new(&controller.settings().roots));
    let router = FileRouter::new(index, local);

    while let Ok(msg) = rx.recv() {
        match msg {
            SettingsMsg::Command(cmd) => {
                let mut effects = controller.apply_command(cmd, &mut registrar);
                if effects.refresh_index {
                    let coverage = router.refresh_status();
                    let status = controller.update_coverage(&coverage);
                    effects.snapshot.index_status = status;
                    let _ =
                        updater.try_send(PanelUpdate::Status(coverage_to_panel_status(&coverage)));
                }
                if effects.appearance_changed {
                    let _ = commander
                        .try_send(HostCommand::AppearanceChanged(effects.snapshot.appearance));
                }
                let _ = commander.try_send(HostCommand::Workbench(WorkbenchUpdate::SyncSnapshot(
                    effects.snapshot,
                )));
            }
            #[cfg(windows)]
            SettingsMsg::Accessibility(a11y) => {
                let _ = controller.update_accessibility(a11y);
                let _ = commander.try_send(HostCommand::AccessibilityChanged(a11y));
            }
        }
    }
}

fn coverage_to_panel_status(coverage: &crate::local::CoverageStatus) -> PanelStatus {
    match *coverage {
        crate::local::CoverageStatus::Online {
            files,
            building: Some(percent),
            ..
        } => {
            let _ = files;
            PanelStatus::IndexBuilding { percent }
        }
        crate::local::CoverageStatus::Online {
            files,
            building: None,
            ..
        } => PanelStatus::IndexReady { files },
        crate::local::CoverageStatus::BusyTemporary
        | crate::local::CoverageStatus::LocalFallbackOffline { .. }
        | crate::local::CoverageStatus::LocalFallbackAccountUnavailable { .. }
        | crate::local::CoverageStatus::LocalFallbackDegraded { .. } => PanelStatus::Offline,
    }
}

/// Non-Windows development fallback host (starts visible, probes optional env a11y flags).
#[cfg(not(windows))]
struct FallbackHost;

#[cfg(not(windows))]
impl WindowHost for FallbackHost {
    fn system_accessibility(&self) -> SystemAccessibility {
        let env_on = |name: &str| std::env::var_os(name).is_some_and(|v| v != "0");
        SystemAccessibility {
            high_contrast: env_on("VANE_HIGH_CONTRAST"),
            reduced_transparency: env_on("VANE_REDUCE_TRANSPARENCY"),
            reduced_motion: env_on("VANE_REDUCE_MOTION"),
            backdrop_supported: false,
        }
    }

    fn configure_window(&self, _handle: NativeWindowHandle) {}

    fn invoking_monitor(&self) -> Option<MonitorWorkArea> {
        None
    }

    fn show_and_focus(&self, _handle: NativeWindowHandle, _target: Option<RectPx>) -> FocusOutcome {
        FocusOutcome::Focused
    }

    fn hide(&self, _handle: NativeWindowHandle) {}

    fn is_visible_and_focused(&self, _handle: NativeWindowHandle) -> bool {
        true
    }

    fn starts_hidden(&self) -> bool {
        false
    }
}

struct QueryRequest {
    revision: Revision,
    raw: String,
    scope: Scope,
}

/// Built-in default provider until index, local, and app/window providers attach in later atoms.
///
/// `SearchCoordinator`'s calculator worker still evaluates live expressions (`= 1920 * 1080 / 16`).
struct IdleProvider;

impl SearchProvider for IdleProvider {
    fn search(&self, _intent: &Intent, _cancel: &AtomicBool, _emit: &mut dyn FnMut(SearchPatch)) {}
}

fn start_dispatch_pump(
    rx: mpsc::Receiver<ActionRequest>,
    commander: HostCommander,
    updater: PanelUpdater,
) {
    let builder = thread::Builder::new().name("vane-dispatch".to_owned());
    let spawned = builder.spawn(move || run_dispatch_pump(rx, commander, updater));
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn action dispatch thread");
    }
}

fn run_dispatch_pump(
    rx: mpsc::Receiver<ActionRequest>,
    commander: HostCommander,
    updater: PanelUpdater,
) {
    let dispatcher = ActionDispatcher::system(None);
    while let Ok(request) = rx.recv() {
        match dispatcher.dispatch(&request) {
            Ok(DispatchOutcome::Dismiss) => {
                let _ = commander.try_send(vane_ui::summon::HostCommand::Dismiss);
            }
            Ok(DispatchOutcome::Copied { notice_l10n_key }) => {
                let _ = updater.try_send(PanelUpdate::Notice(vane_ui::l10n::text(notice_l10n_key)));
            }
            Ok(DispatchOutcome::Command(Command::Quit)) => {
                let _ = commander.try_send(vane_ui::summon::HostCommand::Quit);
            }
            Ok(DispatchOutcome::Command(_)) => {
                let _ = commander.try_send(vane_ui::summon::HostCommand::Dismiss);
            }
            Err(error) => {
                tracing::warn!(%error, action = ?request.action, "action dispatch failed");
            }
        }
    }
}

fn start_preview_pump(rx: mpsc::Receiver<PreviewRequest>, updater: PanelUpdater) {
    let builder = thread::Builder::new().name("vane-preview-pump".to_owned());
    let spawned = builder.spawn(move || run_preview_pump(rx, updater));
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn preview pump thread");
    }
}

fn run_preview_pump(rx: mpsc::Receiver<PreviewRequest>, updater: PanelUpdater) {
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

fn start_search_pump(rx: mpsc::Receiver<QueryRequest>, updater: PanelUpdater) {
    let builder = thread::Builder::new().name("vane-search-pump".to_owned());
    let spawned = builder.spawn(move || run_search_pump(rx, updater));
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn search pump thread");
    }
}

fn run_search_pump(rx: mpsc::Receiver<QueryRequest>, updater: PanelUpdater) {
    let Ok(mut coordinator) = SearchCoordinator::new(Arc::new(IdleProvider)) else {
        tracing::warn!("could not start background SearchCoordinator");
        return;
    };
    let mut active_ui_revision = Revision(0);
    loop {
        while let Ok(req) = rx.try_recv() {
            active_ui_revision = req.revision;
            let _ = coordinator.submit(&req.raw, req.scope);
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
        let Ok(req) = rx.recv() else {
            break;
        };
        active_ui_revision = req.revision;
        let _ = coordinator.submit(&req.raw, req.scope);
    }
}

/// Lightweight zero-dependency `tracing` subscriber that prints `vane::telemetry` events on a
/// background thread so `--trace` never performs synchronous I/O on the summon path.
struct AsyncTelemetrySubscriber {
    tx: SyncSender<String>,
}

impl tracing::Subscriber for AsyncTelemetrySubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "vane::telemetry"
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != "vane::telemetry" {
            return;
        }
        let mut line = String::from("vane_telemetry");
        let mut visitor = LineVisitor(&mut line);
        event.record(&mut visitor);
        let _ = self.tx.try_send(line);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct LineVisitor<'a>(&'a mut String);

impl tracing::field::Visit for LineVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value}", field.name());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value}", field.name());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value}", field.name());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value}", field.name());
    }
}

static TELEMETRY_INSTALLED: OnceLock<()> = OnceLock::new();

fn build_telemetry_subscriber<F>(
    mut sink: F,
) -> (AsyncTelemetrySubscriber, Option<thread::JoinHandle<()>>)
where
    F: FnMut(&str) + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<String>(TELEMETRY_CHANNEL_CAPACITY);
    let join = thread::Builder::new()
        .name("vane-telemetry".to_owned())
        .spawn(move || {
            for line in rx {
                sink(&line);
            }
        })
        .ok();
    (AsyncTelemetrySubscriber { tx }, join)
}

fn install_stderr_telemetry_subscriber() {
    TELEMETRY_INSTALLED.get_or_init(|| {
        let (subscriber, _join) = build_telemetry_subscriber(|line| {
            let stderr = io::stderr();
            let mut lock = stderr.lock();
            let _ = writeln!(lock, "{line}");
            let _ = lock.flush();
        });
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::build_telemetry_subscriber;

    #[test]
    fn telemetry_subscriber_flushes_vane_events_on_background_writer() {
        let (line_tx, line_rx) = mpsc::channel();
        let (subscriber, join) = build_telemetry_subscriber(move |line| {
            let _ = line_tx.send(line.to_owned());
        });

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "other::target", ignored = true, "noise");
            tracing::info!(
                target: "vane::telemetry",
                summon_seq = 1_u64,
                kind = "cold",
                hotkey_to_present_us = 4200_u128,
                focus_granted = true,
                "summon_presented"
            );
            let emitted = line_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("telemetry line should flush while resident runner is active");
            assert!(emitted.starts_with("vane_telemetry "), "got: {emitted}");
            assert!(emitted.contains("summon_seq=1"), "got: {emitted}");
            assert!(emitted.contains("kind=cold"), "got: {emitted}");
            assert!(
                emitted.contains("hotkey_to_present_us=4200"),
                "got: {emitted}"
            );
            assert!(emitted.contains("focus_granted=true"), "got: {emitted}");
            assert!(emitted.contains("summon_presented"), "got: {emitted}");
            assert!(
                line_rx.try_recv().is_err(),
                "non-telemetry targets must not be forwarded"
            );
        });

        if let Some(handle) = join {
            handle.join().expect("telemetry thread should exit cleanly");
        }
    }
}
