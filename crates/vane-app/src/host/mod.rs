//! Resident launcher host orchestration connecting `vane-ui` to OS windowing and search.
//!
//! Owns platform window hosts, background `SearchCoordinator` bridging (so the UI thread
//! never holds locks or blocks on search/calc), and optional non-blocking telemetry output.

pub mod focus;
mod search_pump;
pub mod startup;
pub mod trim;
pub mod visibility;
#[cfg(windows)]
pub mod windows;
pub mod wiring;

use std::io::{self, Write};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::Instant;

use vane_core::actions::ActionRequest;
use vane_core::query::WindowId;
use vane_ui::panel::{
    ActionCallback, PanelStatus, PreviewRequest, PreviewRequestCallback, QueryCallback,
};
#[cfg(windows)]
use vane_ui::summon::HotkeyRegistration;
#[cfg(not(windows))]
use vane_ui::summon::{FocusOutcome, MonitorWorkArea, NativeWindowHandle, RectPx};
use vane_ui::summon::{
    HostCommand, HostCommander, PanelUpdater, ResidentConfig, WindowHost, run_resident,
};
use vane_ui::theme::{BackdropPreference, SystemAccessibility, ThemeChoice};
use vane_ui::workbench::{WorkbenchCommandCallback, WorkbenchUpdate};

use crate::catalog::{AppCatalog, WindowCatalog};
use crate::dispatch::ActionDispatcher;
use crate::index::IndexClient;
use crate::local::{FileRouter, LocalFiles};
use crate::resident::app_icon;
#[cfg(not(windows))]
use crate::settings::FallbackHotkeyRegistrar;
#[cfg(windows)]
use crate::settings::UnavailableHotkeyRegistrar;
use crate::settings::{HotkeyRegistrar, LaunchSettings, SettingsController, SettingsStore};
use visibility::VisibilityHooks;
use wiring::{
    ResidentSearchProvider, SearchMsg, SettingsMsg, SettingsPumpDeps, catalog_refresh_notifier,
    effective_roots, run_dispatch_pump, run_preview_pump, run_search_pump, run_settings_pump,
};

const ACTION_CHANNEL_CAPACITY: usize = 16;
const QUERY_CHANNEL_CAPACITY: usize = 16;
const PREVIEW_CHANNEL_CAPACITY: usize = 16;
const SETTINGS_CHANNEL_CAPACITY: usize = 16;
const TELEMETRY_CHANNEL_CAPACITY: usize = 64;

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
    launch_resident_with(options, startup::acquire_platform_singleton, run_resident);
}

/// Launch with injectable singleton acquisition and GPUI runner (seam for startup tests).
pub fn launch_resident_with<A, R>(options: ResidentOptions, acquire: A, run: R)
where
    A: FnOnce(&Arc<startup::WakeRelay>) -> startup::Singleton,
    R: FnOnce(ResidentConfig),
{
    let relay = startup::WakeRelay::new();
    let singleton = acquire(&relay);
    if singleton.should_exit() {
        return;
    }
    let _wake_guard = singleton;

    let started_at = Instant::now();
    if options.trace_stderr {
        install_stderr_telemetry_subscriber();
    }
    run(build_resident_config(options, relay, started_at));
}

/// Assemble the resident window config: UI callbacks, worker channels and the deferred worker boot.
fn build_resident_config(
    options: ResidentOptions,
    relay: Arc<startup::WakeRelay>,
    started_at: Instant,
) -> ResidentConfig {
    let host = create_platform_host();
    let accessibility = host.system_accessibility();
    let controller = load_initial_settings(options, accessibility);
    let appearance = controller.appearance();
    let workbench_initial = controller.snapshot();
    let initial_hotkey = controller.settings().hotkey;
    let initial_toggles = controller.settings().providers;
    let initial_roots = effective_roots(&controller.settings().roots);

    let (search_tx, search_rx) = mpsc::sync_channel::<SearchMsg>(QUERY_CHANNEL_CAPACITY);
    let query_tx = search_tx.clone();
    let on_query: QueryCallback = Arc::new(move |revision, raw, scope, _intent| {
        let _ = query_tx.try_send(SearchMsg::Query {
            revision,
            raw: raw.to_owned(),
            scope,
        });
    });
    let hooks = VisibilityHooks::new(&search_tx);
    let (on_hide, on_summon) = (Arc::clone(&hooks.on_hide), Arc::clone(&hooks.on_summon));

    let (preview_tx, preview_rx) = mpsc::sync_channel::<PreviewRequest>(PREVIEW_CHANNEL_CAPACITY);
    let on_preview_request: PreviewRequestCallback = Arc::new(move |request| {
        let _ = preview_tx.try_send(request);
    });

    let (action_tx, action_rx) = mpsc::sync_channel::<ActionRequest>(ACTION_CHANNEL_CAPACITY);
    let on_action: ActionCallback =
        Arc::new(move |request| action_tx.try_send(request.clone()).is_ok());

    let (settings_tx, settings_rx) = mpsc::sync_channel::<SettingsMsg>(SETTINGS_CHANNEL_CAPACITY);
    let wb_settings_tx = settings_tx.clone();
    let on_workbench_command: WorkbenchCommandCallback = Arc::new(move |command| {
        let _ = wb_settings_tx.try_send(SettingsMsg::Command(command));
    });

    let host_for_ready = Arc::clone(&host);
    ResidentConfig {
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
        on_workbench_window: Some(Arc::new(|handle| app_icon::apply_window_icons(handle.0))),
        on_hide: Some(on_hide),
        on_summon: Some(on_summon),
        on_ready: Some(Box::new(move |commander, updater, native_handle| {
            relay.attach(commander.clone());
            app_icon::apply_window_icons(native_handle.0);
            hooks.schedule_ready_trim();
            boot_resident_workers(ResidentWorkerBoot {
                controller,
                host: host_for_ready,
                initial_hotkey,
                initial_toggles,
                initial_roots,
                search_tx,
                search_rx,
                action_rx,
                preview_rx,
                settings_tx,
                settings_rx,
                commander,
                updater,
                native_handle,
                started_at,
            });
        })),
    }
}

struct ResidentWorkerBoot {
    controller: SettingsController,
    host: Arc<dyn WindowHost>,
    initial_hotkey: crate::settings::HotkeyBinding,
    initial_toggles: crate::settings::ProviderToggles,
    initial_roots: crate::local::roots::ApprovedRoots,
    search_tx: SyncSender<SearchMsg>,
    search_rx: mpsc::Receiver<SearchMsg>,
    action_rx: mpsc::Receiver<ActionRequest>,
    preview_rx: mpsc::Receiver<PreviewRequest>,
    settings_tx: SyncSender<SettingsMsg>,
    settings_rx: mpsc::Receiver<SettingsMsg>,
    commander: HostCommander,
    updater: PanelUpdater,
    native_handle: vane_ui::summon::NativeWindowHandle,
    started_at: Instant,
}

fn boot_resident_workers(boot: ResidentWorkerBoot) {
    let file_router = Arc::new(FileRouter::new(
        IndexClient::service(),
        LocalFiles::new(boot.initial_roots),
    ));
    let toggles = Arc::new(RwLock::new(boot.initial_toggles));
    let apps = AppCatalog::new().ok().map(Arc::new);
    let windows = WindowCatalog::new().ok().map(Arc::new);
    if let Some(ref catalog) = apps {
        catalog.request_refresh();
    }
    if let Some(ref catalog) = windows {
        if boot.native_handle.0 != 0 {
            catalog.exclude_window(WindowId(boot.native_handle.0 as u64));
        }
        catalog.set_refresh_listener(catalog_refresh_notifier(&boot.search_tx));
        catalog.request_refresh();
    }

    let platform_registrar = start_platform_listeners(
        boot.commander.clone(),
        boot.host,
        boot.initial_hotkey,
        boot.settings_tx.clone(),
    );
    start_settings_pump(
        boot.controller,
        boot.settings_rx,
        platform_registrar,
        SettingsPumpDeps {
            file_router: Arc::clone(&file_router),
            toggles: Arc::clone(&toggles),
            search_tx: boot.search_tx,
            commander: boot.commander.clone(),
            updater: boot.updater.clone(),
        },
    );
    start_dispatch_pump(
        boot.action_rx,
        ActionDispatcher::system(windows.clone()),
        boot.commander,
        boot.updater.clone(),
        boot.settings_tx,
        build_rescan_callback(Arc::clone(&file_router), apps.clone(), windows.clone()),
    );
    start_preview_pump(boot.preview_rx, boot.updater.clone());
    if let (Some(apps), Some(windows)) = (apps, windows) {
        let provider = Arc::new(ResidentSearchProvider::new(
            Arc::clone(&file_router),
            apps,
            windows,
            toggles,
        ));
        start_search_pump(
            boot.search_rx,
            provider,
            file_router,
            boot.initial_toggles,
            boot.updater,
        );
    } else {
        tracing::warn!("could not start resident app/window catalogs; falling back to file router");
        start_search_pump(
            boot.search_rx,
            Arc::clone(&file_router) as Arc<dyn crate::search::SearchProvider>,
            file_router,
            boot.initial_toggles,
            boot.updater,
        );
    }
    let ready_us = boot.started_at.elapsed().as_micros();
    tracing::info!(
        target: "vane::telemetry",
        startup_to_ready_us = ready_us,
        "resident_ready"
    );
}

fn build_rescan_callback(
    file_router: Arc<FileRouter>,
    apps: Option<Arc<AppCatalog>>,
    windows: Option<Arc<WindowCatalog>>,
) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        file_router.local_files().evict_cache();
        if let Some(ref catalog) = apps {
            catalog.request_refresh();
        }
        if let Some(ref catalog) = windows {
            catalog.request_refresh();
        }
    })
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

enum AppHotkeyRegistrar {
    #[cfg(windows)]
    Win32(windows::HotkeyThreadRegistrar),
    #[cfg(windows)]
    Unavailable(UnavailableHotkeyRegistrar),
    #[cfg(not(windows))]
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
            #[cfg(windows)]
            Self::Unavailable(inner) => inner.register(binding),
            #[cfg(not(windows))]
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
            #[cfg(windows)]
            Self::Unavailable(inner) => inner.unregister(handle),
            #[cfg(not(windows))]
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

    match windows::HotkeyListener::spawn_with_binding(commander.clone(), initial_hotkey) {
        Ok((listener, registrar, initial)) => {
            let _ = HOTKEY_LISTENER.set(listener);
            PlatformRegistrar {
                registrar: AppHotkeyRegistrar::Win32(registrar),
                initial_slot: initial.map(|slot| (slot.binding, slot.handle)),
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not start global hotkey listener");
            let _ = commander.try_send(HostCommand::HotkeyStatus(HotkeyRegistration::Unavailable));
            PlatformRegistrar {
                registrar: AppHotkeyRegistrar::Unavailable(UnavailableHotkeyRegistrar),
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
    deps: SettingsPumpDeps,
) {
    if let Some((binding, handle)) = platform.initial_slot {
        controller.attach_active_hotkey(binding, handle);
    }
    let _ = deps
        .commander
        .try_send(HostCommand::Workbench(WorkbenchUpdate::SyncSnapshot(
            controller.snapshot(),
        )));
    let builder = thread::Builder::new().name("vane-settings".to_owned());
    let spawned = builder.spawn(move || {
        run_settings_pump(controller, rx, platform.registrar, deps);
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn settings pump thread");
    }
}

fn start_dispatch_pump(
    rx: mpsc::Receiver<ActionRequest>,
    dispatcher: ActionDispatcher,
    commander: HostCommander,
    updater: PanelUpdater,
    settings_tx: SyncSender<SettingsMsg>,
    on_rescan: Arc<dyn Fn() + Send + Sync>,
) {
    let builder = thread::Builder::new().name("vane-dispatch".to_owned());
    let spawned = builder.spawn(move || {
        run_dispatch_pump(rx, dispatcher, commander, updater, settings_tx, on_rescan);
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn action dispatch thread");
    }
}

fn start_preview_pump(rx: mpsc::Receiver<PreviewRequest>, updater: PanelUpdater) {
    let builder = thread::Builder::new().name("vane-preview-pump".to_owned());
    let spawned = builder.spawn(move || run_preview_pump(rx, updater));
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn preview pump thread");
    }
}

fn start_search_pump(
    rx: mpsc::Receiver<SearchMsg>,
    provider: Arc<dyn crate::search::SearchProvider>,
    file_router: Arc<FileRouter>,
    initial_toggles: crate::settings::ProviderToggles,
    updater: PanelUpdater,
) {
    let builder = thread::Builder::new().name("vane-search-pump".to_owned());
    let spawned = builder.spawn(move || {
        run_search_pump(rx, provider, file_router, initial_toggles, updater);
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not spawn search pump thread");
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
    use std::cell::Cell;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::startup::Singleton;
    use super::{ResidentOptions, build_telemetry_subscriber, launch_resident_with};

    #[test]
    fn second_launch_never_starts_the_resident_host() {
        for outcome in [Singleton::WokeExisting, Singleton::Unresponsive] {
            let ran = Cell::new(false);
            launch_resident_with(ResidentOptions::default(), |_| outcome, |_| ran.set(true));
            assert!(
                !ran.get(),
                "an existing instance must be woken instead of starting a duplicate host"
            );
        }
    }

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
