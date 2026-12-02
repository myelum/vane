//! End-to-end integration tests for F14 Settings Workbench controller wiring:
//! atomic `launch.toml` persistence, corrupt-store recovery, transactional hotkey rebind
//! failure retention, live OS accessibility overrides, and index coverage mapping.

use std::collections::HashSet;
use std::fs;

use tempfile::TempDir;
use vane_app::local::CoverageStatus;
use vane_app::settings::{
    HotkeyBinding, HotkeyHandle, HotkeyRegError, HotkeyRegistrar, SettingsController,
    SettingsStore, coverage_to_workbench_status,
};
use vane_ui::theme::{BackdropPreference, SystemAccessibility, ThemeChoice};
use vane_ui::workbench::{
    HotkeyRebindFeedback, ProviderKind, WorkbenchCommand, WorkbenchIndexStatus,
};

struct FakeRegistrar {
    next_id: i32,
    conflicting: HashSet<HotkeyBinding>,
    registered: Vec<(HotkeyHandle, HotkeyBinding)>,
    unregistered: Vec<HotkeyHandle>,
}

impl FakeRegistrar {
    fn new() -> Self {
        Self {
            next_id: 10,
            conflicting: HashSet::new(),
            registered: Vec::new(),
            unregistered: Vec::new(),
        }
    }

    fn conflict(&mut self, chord: &str) {
        let parsed = chord.parse::<HotkeyBinding>();
        assert!(parsed.is_ok(), "valid conflict chord: {chord}");
        if let Ok(binding) = parsed {
            self.conflicting.insert(binding);
        }
    }
}

impl HotkeyRegistrar for FakeRegistrar {
    fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
        binding.validate()?;
        if self.conflicting.contains(&binding) {
            return Err(HotkeyRegError::AlreadyRegistered);
        }
        self.next_id += 1;
        let handle = HotkeyHandle(self.next_id);
        self.registered.push((handle, binding));
        Ok(handle)
    }

    fn unregister(&mut self, handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
        self.unregistered.push(handle);
        Ok(())
    }
}

#[test]
fn corrupt_store_preserved_on_load_and_recovered_explicitly() {
    let tmp = TempDir::new().expect("temp dir");
    let path = tmp.path().join("launch.toml");
    fs::write(&path, "schema_version = 1\nnot valid toml = [[[\n").expect("write corrupt toml");

    let store = SettingsStore::new(path.clone());
    let mut ctrl = SettingsController::load(store.clone(), SystemAccessibility::default());

    let snap = ctrl.snapshot();
    assert!(
        snap.corrupt_store.is_some(),
        "corrupt launch.toml must populate corrupt_store banner"
    );
    assert!(
        !path.exists(),
        "corrupt launch.toml must be renamed aside and NOT overwritten before user recovery"
    );

    let mut reg = FakeRegistrar::new();
    let effects = ctrl.apply_command(WorkbenchCommand::RecoverCorruptStore, &mut reg);
    assert!(
        effects.snapshot.corrupt_store.is_none(),
        "recovery must clear corrupt_store banner"
    );
    assert!(
        path.exists(),
        "explicit recovery must write clean defaults to launch.toml"
    );

    let reloaded = SettingsController::load(store, SystemAccessibility::default());
    assert!(reloaded.snapshot().corrupt_store.is_none());
}

#[test]
fn failed_hotkey_rebind_retains_active_shortcut_and_succeeding_rebind_persists() {
    let tmp = TempDir::new().expect("temp dir");
    let path = tmp.path().join("launch.toml");
    let store = SettingsStore::new(path);
    let mut ctrl = SettingsController::load(store.clone(), SystemAccessibility::default());
    ctrl.attach_active_hotkey(HotkeyBinding::primary_default(), HotkeyHandle(1));

    let mut reg = FakeRegistrar::new();
    reg.conflict("Ctrl+Alt+Space");

    // Conflicting rebind fails visibly and keeps Alt+Space active.
    let failed = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Ctrl+Alt+Space".to_owned()),
        &mut reg,
    );
    assert_eq!(failed.snapshot.active_hotkey.as_deref(), Some("Alt+Space"));
    assert!(
        matches!(
            failed.snapshot.hotkey_feedback,
            HotkeyRebindFeedback::Failed {
                ref attempted,
                ref kept,
                ref detail,
            } if attempted == "Ctrl+Alt+Space"
                && kept.as_deref() == Some("Alt+Space")
                && detail == &vane_ui::l10n::text("hotkey-err-already-registered")
        ),
        "expected Failed feedback retaining Alt+Space with localized detail, got {:?}",
        failed.snapshot.hotkey_feedback
    );
    assert!(
        reg.unregistered.is_empty(),
        "failed rebind must never unregister the previous working slot"
    );

    // Invalid syntax also fails visibly with localized Fluent copy and keeps Alt+Space active.
    let invalid = ctrl.apply_command(WorkbenchCommand::RebindHotkey("Space".to_owned()), &mut reg);
    assert_eq!(invalid.snapshot.active_hotkey.as_deref(), Some("Alt+Space"));
    assert!(matches!(
        invalid.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Failed { ref detail, .. }
            if detail == &vane_ui::l10n::text("hotkey-err-missing-modifier")
    ));

    // Clean rebind to Ctrl+Shift+Space registers new first, persists, and retires handle 1.
    let ok = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Ctrl+Shift+Space".to_owned()),
        &mut reg,
    );
    assert_eq!(
        ok.snapshot.active_hotkey.as_deref(),
        Some("Ctrl+Shift+Space")
    );
    assert_eq!(
        ok.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Saved {
            active: "Ctrl+Shift+Space".to_owned()
        }
    );
    assert_eq!(reg.unregistered, vec![HotkeyHandle(1)]);

    let reloaded = SettingsController::load(store, SystemAccessibility::default());
    assert_eq!(
        reloaded.settings().hotkey.to_string(),
        "Ctrl+Shift+Space",
        "persisted hotkey chord should reload from launch.toml"
    );
    assert_eq!(
        reloaded.snapshot().active_hotkey,
        None,
        "reloaded controller must stay explicitly unregistered until OS registration confirms"
    );
}

#[test]
fn theme_backdrop_providers_persist_and_os_accessibility_overrides_without_clobbering() {
    let tmp = TempDir::new().expect("temp dir");
    let store = SettingsStore::new(tmp.path().join("launch.toml"));
    let mut ctrl = SettingsController::load(
        store.clone(),
        SystemAccessibility {
            backdrop_supported: true,
            ..SystemAccessibility::default()
        },
    );
    let mut reg = FakeRegistrar::new();

    let e1 = ctrl.apply_command(WorkbenchCommand::SetTheme(ThemeChoice::Dark), &mut reg);
    assert!(e1.appearance_changed);
    let e2 = ctrl.apply_command(
        WorkbenchCommand::SetBackdrop(BackdropPreference::Mica),
        &mut reg,
    );
    assert!(e2.appearance_changed);
    let e3 = ctrl.apply_command(
        WorkbenchCommand::ToggleProvider {
            provider: ProviderKind::Content,
            enabled: false,
        },
        &mut reg,
    );
    assert!(!e3.appearance_changed);
    assert!(!e3.snapshot.providers.content);

    // OS reduced transparency forces matte effectively while keeping user's saved Mica preference.
    let snap = ctrl.update_accessibility(SystemAccessibility {
        reduced_transparency: true,
        backdrop_supported: true,
        ..SystemAccessibility::default()
    });
    assert_eq!(snap.appearance.backdrop, BackdropPreference::Mica);
    assert_eq!(
        snap.appearance.effective_backdrop(),
        BackdropPreference::Opaque
    );

    let reloaded = SettingsController::load(store, SystemAccessibility::default());
    assert_eq!(reloaded.snapshot().appearance.choice, ThemeChoice::Dark);
    assert_eq!(
        reloaded.snapshot().appearance.backdrop,
        BackdropPreference::Mica
    );
    assert!(!reloaded.snapshot().providers.content);
}

#[test]
fn coverage_status_maps_all_five_index_states_for_workbench() {
    assert_eq!(
        coverage_to_workbench_status(&CoverageStatus::Online {
            files: 12_345,
            building: Some(72),
            unknown_revision: true,
        }),
        WorkbenchIndexStatus::Online {
            files: 12_345,
            building: Some(72),
            unknown_revision: true,
        }
    );
    assert_eq!(
        coverage_to_workbench_status(&CoverageStatus::BusyTemporary),
        WorkbenchIndexStatus::BusyTemporary
    );
    assert_eq!(
        coverage_to_workbench_status(&CoverageStatus::LocalFallbackDegraded {
            roots: 3,
            truncated: false,
            degraded_volumes: 1,
        }),
        WorkbenchIndexStatus::Degraded {
            roots: 3,
            degraded_volumes: 1,
        }
    );
    assert_eq!(
        coverage_to_workbench_status(&CoverageStatus::LocalFallbackOffline {
            roots: 2,
            truncated: true,
        }),
        WorkbenchIndexStatus::Offline { roots: 2 }
    );
    assert_eq!(
        coverage_to_workbench_status(&CoverageStatus::LocalFallbackAccountUnavailable {
            roots: 2,
            truncated: false,
        }),
        WorkbenchIndexStatus::AccountUnavailable { roots: 2 }
    );
}

#[test]
fn unregistered_startup_hotkey_retries_same_chord_against_registrar() {
    let tmp = TempDir::new().expect("temp dir");
    let store = SettingsStore::new(tmp.path().join("launch.toml"));
    let mut ctrl = SettingsController::load(store, SystemAccessibility::default());
    // Intentionally do NOT call attach_active_hotkey: startup registration failed.

    let mut reg = FakeRegistrar::new();
    let effects = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Alt+Space".to_owned()),
        &mut reg,
    );
    assert_eq!(
        reg.registered.len(),
        1,
        "retrying the same chord when unregistered MUST invoke OS registrar"
    );
    assert!(matches!(
        effects.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Saved { .. }
    ));
}

#[test]
fn unchanged_hotkey_noop_does_not_clear_corrupt_store_banner() {
    let tmp = TempDir::new().expect("temp dir");
    let path = tmp.path().join("launch.toml");
    fs::write(&path, "not valid toml = [[[\n").expect("write corrupt");

    let store = SettingsStore::new(path.clone());
    let mut ctrl = SettingsController::load(store, SystemAccessibility::default());
    ctrl.attach_active_hotkey(HotkeyBinding::primary_default(), HotkeyHandle(1));
    assert!(ctrl.snapshot().corrupt_store.is_some());

    let mut reg = FakeRegistrar::new();
    let effects = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Alt+Space".to_owned()),
        &mut reg,
    );
    assert!(
        effects.snapshot.corrupt_store.is_some(),
        "unchanged hotkey no-op did not save to disk and must NOT clear corrupt banner"
    );
    assert!(!path.exists(), "no-op rebind must not create launch.toml");
}

#[cfg(unix)]
#[test]
fn failed_corrupt_backup_disables_saving_so_original_file_is_never_overwritten() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("locked-config");
    fs::create_dir_all(&dir).expect("create dir");
    let path = dir.join("launch.toml");
    let original = "schema_version = 1\ncorrupt = [[[\n";
    fs::write(&path, original).expect("write original corrupt file");

    // Make parent directory read-only so preserving (renaming) corrupt file fails.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod 555");
    let store = SettingsStore::new(path.clone());
    let mut ctrl = SettingsController::load(store, SystemAccessibility::default());
    // Restore write permission afterward so TempDir cleanup and any rogue save could write.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod 755");

    assert!(
        ctrl.snapshot().persistence_error.is_some(),
        "failed corrupt preservation must surface persistence_error"
    );

    let mut reg = FakeRegistrar::new();
    let _ = ctrl.apply_command(WorkbenchCommand::SetTheme(ThemeChoice::Dark), &mut reg);
    let _ = ctrl.apply_command(WorkbenchCommand::RecoverCorruptStore, &mut reg);

    let after = fs::read_to_string(&path).expect("original file must still exist");
    assert_eq!(
        after, original,
        "saving MUST stay disabled after load/backup failure so original file is never overwritten"
    );
}

#[test]
fn unavailable_hotkey_registrar_keeps_shortcut_unavailable_and_surfaces_localized_error() {
    use vane_app::settings::UnavailableHotkeyRegistrar;

    let tmp = TempDir::new().expect("temp dir");
    let store = SettingsStore::new(tmp.path().join("launch.toml"));
    let mut ctrl = SettingsController::load(store, SystemAccessibility::default());
    assert_eq!(ctrl.snapshot().active_hotkey, None);

    let mut unavailable = UnavailableHotkeyRegistrar;
    let effects = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Ctrl+Alt+Space".to_owned()),
        &mut unavailable,
    );
    assert_eq!(effects.snapshot.active_hotkey, None);
    assert_eq!(
        effects.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Failed {
            attempted: "Ctrl+Alt+Space".to_owned(),
            kept: None,
            detail: vane_ui::l10n::text("hotkey-err-listener-unavailable"),
        }
    );
}

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use vane_app::catalog::launch::{LaunchBackend, LaunchError};
use vane_app::catalog::{
    AppCatalog, AppDiscoveryBackend, AppSource, LiveWindowState, OpenWindow, RawApp, SwitchError,
    WindowBackend, WindowCatalog, WindowIdentity,
};
use vane_app::clipboard::{ClipboardError, ClipboardWriter};
use vane_app::dispatch::{ActionDispatcher, DispatchError, ShellOpenBackend};
use vane_app::host::focus::FocusError;
use vane_app::host::wiring::{
    ResidentSearchProvider, SearchMsg, SettingsMsg, SettingsPumpDeps, builtin_command_candidates,
    run_dispatch_pump, run_search_pump, run_settings_pump,
};
use vane_app::index::{
    Clock, IndexClient, PipeError, PipeTransport, Query, QueryTerm, Response, Status, VolumeStatus,
};
use vane_app::local::roots::ApprovedRoots;
use vane_app::local::{FileRouter, LocalFiles};
use vane_app::settings::ProviderToggles;
use vane_core::actions::{ActionId, ActionRequest, ActionTarget};
use vane_core::query::{Command, Revision, Scope, TargetId, WindowId};
use vane_core::rank::{Kind, Launch, Target};
use vane_ui::summon::{
    HostCommand, HostCommandReceiver, HostCommander, PanelUpdate, PanelUpdateReceiver, PanelUpdater,
};
use vane_ui::workbench::WorkbenchUpdate;

struct OneApp(RawApp);
impl AppDiscoveryBackend for OneApp {
    fn discover(&self) -> Vec<RawApp> {
        vec![self.0.clone()]
    }
}

struct OneWindow {
    win: OpenWindow,
    activated: Mutex<Vec<WindowId>>,
}
impl WindowBackend for OneWindow {
    fn enumerate_windows(&self, _exclude_pid: u32) -> Vec<OpenWindow> {
        vec![self.win.clone()]
    }
    fn inspect_window(&self, hwnd: WindowId) -> Option<LiveWindowState> {
        (hwnd == self.win.identity.hwnd).then(|| LiveWindowState {
            pid: self.win.identity.pid,
            process_start_ticks: self.win.identity.process_start_ticks,
            process_image: self.win.identity.process_image.clone(),
            minimized: false,
        })
    }
    fn restore_minimized(&self, _hwnd: WindowId) -> Result<(), SwitchError> {
        Ok(())
    }
    fn activate_window(&self, hwnd: WindowId) -> Result<(), FocusError> {
        self.activated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hwnd);
        Ok(())
    }
}

struct FixedClock(Instant);
impl Clock for FixedClock {
    fn now(&self) -> Instant {
        self.0
    }
}

struct ProbePipe {
    pending: Option<Response>,
    drops: Arc<AtomicUsize>,
}
impl Drop for ProbePipe {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}
impl PipeTransport for ProbePipe {
    fn write_query(&mut self, query: &Query, _deadline: Instant) -> Result<(), PipeError> {
        self.pending = Some(match query.request.terms.as_slice() {
            [QueryTerm::VersionV1] => Response::VersionV1 {
                generation: query.generation,
                revision: 3,
                build: "test".into(),
            },
            [QueryTerm::StatusV1] => Response::StatusV1 {
                generation: query.generation,
                status: Status {
                    volumes: vec![VolumeStatus {
                        root: "C:\\".into(),
                        entries: 42,
                        progress: None,
                        errors: Vec::new(),
                        total_files: Some(42),
                    }],
                },
            },
            _ => Response::Status {
                generation: query.generation,
                status: Status::default(),
            },
        });
        Ok(())
    }
    fn read_response(
        &mut self,
        _deadline: Instant,
        _cancel: &dyn Fn() -> bool,
    ) -> Result<Response, PipeError> {
        self.pending.take().ok_or(PipeError::InvalidResponse)
    }
}

struct FailClipboard;
impl ClipboardWriter for FailClipboard {
    fn write_text(&self, _text: &str) -> Result<(), ClipboardError> {
        Err(ClipboardError::OpenFailed { code: 5 })
    }
    fn write_files(&self, _paths: &[PathBuf]) -> Result<(), ClipboardError> {
        Err(ClipboardError::OpenFailed { code: 5 })
    }
}

struct NoopLaunch;
impl LaunchBackend for NoopLaunch {
    fn open_shortcut(&self, _p: &Path) -> Result<(), LaunchError> {
        Ok(())
    }
    fn open_program(&self, _p: &Path, _a: &[String]) -> Result<(), LaunchError> {
        Ok(())
    }
    fn activate_aumid(&self, _a: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

struct NoopShell;
impl ShellOpenBackend for NoopShell {
    fn open_path(&self, _p: &Path) -> Result<(), DispatchError> {
        Ok(())
    }
    fn reveal_path(&self, _p: &Path) -> Result<(), DispatchError> {
        Ok(())
    }
}

struct ResidentHarness {
    _tmp: TempDir,
    note_file: PathBuf,
    win_backend: Arc<OneWindow>,
    file_router: Arc<FileRouter>,
    toggles: Arc<RwLock<ProviderToggles>>,
    pipe_drops: Arc<AtomicUsize>,
    rescan_hits: Arc<AtomicUsize>,
    search_tx: Option<mpsc::SyncSender<SearchMsg>>,
    settings_tx: Option<mpsc::SyncSender<SettingsMsg>>,
    action_tx: Option<mpsc::SyncSender<ActionRequest>>,
    cmd_rx: HostCommandReceiver,
    upd_rx: PanelUpdateReceiver,
    threads: Vec<thread::JoinHandle<()>>,
}

fn build_test_catalogs() -> io::Result<(Arc<AppCatalog>, Arc<OneWindow>, Arc<WindowCatalog>)> {
    let app_catalog = Arc::new(AppCatalog::with_backend(Arc::new(OneApp(RawApp {
        name: "Roadmap Editor".into(),
        detail: "App".into(),
        keywords: "editor".into(),
        launch: Launch::AppUserModelId("Contoso.Editor_8wekyb3d8bbwe!App".into()),
        resolved_target: None,
        target_args: None,
        aumid: Some("Contoso.Editor_8wekyb3d8bbwe!App".into()),
        source: AppSource::AppsFolder,
    })))?);
    assert!(app_catalog.refresh_blocking(Duration::from_secs(2)));

    let win_backend = Arc::new(OneWindow {
        win: OpenWindow {
            identity: WindowIdentity {
                hwnd: WindowId(0xBEEF),
                pid: 4321,
                process_start_ticks: Some(77_777),
                process_image: Some("c:/apps/roadmap.exe".into()),
            },
            title: "Roadmap Window".into(),
            app_name: "roadmap".into(),
        },
        activated: Mutex::new(Vec::new()),
    });
    let win_catalog = Arc::new(WindowCatalog::with_backend(win_backend.clone(), 1)?);
    assert!(win_catalog.refresh_blocking(Duration::from_secs(2)));
    Ok((app_catalog, win_backend, win_catalog))
}

impl ResidentHarness {
    fn spawn() -> io::Result<Self> {
        let tmp = TempDir::new()?;
        let root_dir = tmp.path().join("docs");
        fs::create_dir_all(&root_dir)?;
        let note_file = root_dir.join("roadmap.md");
        fs::write(&note_file, "needle_alpha content line\n")?;

        let (app_catalog, win_backend, win_catalog) = build_test_catalogs()?;
        let pipe_drops = Arc::new(AtomicUsize::new(0));
        let connector_drops = Arc::clone(&pipe_drops);
        let index_client = IndexClient::with_connector(
            Box::new(move || {
                Ok(Box::new(ProbePipe {
                    pending: None,
                    drops: Arc::clone(&connector_drops),
                }))
            }),
            Arc::new(FixedClock(Instant::now())),
        );
        let file_router = Arc::new(FileRouter::new(
            index_client,
            LocalFiles::new(ApprovedRoots::new([&root_dir])),
        ));
        let toggles = Arc::new(RwLock::new(ProviderToggles::default()));
        let provider = Arc::new(ResidentSearchProvider::new(
            Arc::clone(&file_router),
            app_catalog,
            Arc::clone(&win_catalog),
            Arc::clone(&toggles),
        ));

        let (commander, cmd_rx) = HostCommander::channel(32);
        let (updater, upd_rx) = PanelUpdater::channel(32);
        let (search_tx, search_rx) = mpsc::sync_channel::<SearchMsg>(16);
        let (settings_tx, settings_rx) = mpsc::sync_channel::<SettingsMsg>(16);
        let (action_tx, action_rx) = mpsc::sync_channel::<ActionRequest>(16);

        let store = SettingsStore::new(tmp.path().join("launch.toml"));
        let ctrl = SettingsController::load(store, SystemAccessibility::default());
        let rescan_hits = Arc::new(AtomicUsize::new(0));
        let threads = spawn_resident_threads(ResidentThreadsArgs {
            ctrl,
            settings_rx,
            search_rx,
            action_rx,
            provider,
            file_router: Arc::clone(&file_router),
            win_catalog,
            toggles: Arc::clone(&toggles),
            search_tx: search_tx.clone(),
            settings_tx: settings_tx.clone(),
            commander,
            updater,
            rescan_hits: Arc::clone(&rescan_hits),
        });

        Ok(Self {
            _tmp: tmp,
            note_file,
            win_backend,
            file_router,
            toggles,
            pipe_drops,
            rescan_hits,
            search_tx: Some(search_tx),
            settings_tx: Some(settings_tx),
            action_tx: Some(action_tx),
            cmd_rx,
            upd_rx,
            threads,
        })
    }

    fn recv_panel(&self, pred: impl Fn(&PanelUpdate) -> bool) -> Option<PanelUpdate> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let Ok(upd) = self.upd_rx.try_recv() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            if pred(&upd) {
                return Some(upd);
            }
        }
        None
    }

    fn recv_host(&self, pred: impl Fn(&HostCommand) -> bool) -> Option<HostCommand> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let Ok(cmd) = self.cmd_rx.try_recv() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            if pred(&cmd) {
                return Some(cmd);
            }
        }
        None
    }
}

impl Drop for ResidentHarness {
    fn drop(&mut self) {
        self.action_tx = None;
        self.settings_tx = None;
        self.search_tx = None;
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

struct ResidentThreadsArgs {
    ctrl: SettingsController,
    settings_rx: mpsc::Receiver<SettingsMsg>,
    search_rx: mpsc::Receiver<SearchMsg>,
    action_rx: mpsc::Receiver<ActionRequest>,
    provider: Arc<ResidentSearchProvider>,
    file_router: Arc<FileRouter>,
    win_catalog: Arc<WindowCatalog>,
    toggles: Arc<RwLock<ProviderToggles>>,
    search_tx: mpsc::SyncSender<SearchMsg>,
    settings_tx: mpsc::SyncSender<SettingsMsg>,
    commander: HostCommander,
    updater: PanelUpdater,
    rescan_hits: Arc<AtomicUsize>,
}

fn spawn_resident_threads(args: ResidentThreadsArgs) -> Vec<thread::JoinHandle<()>> {
    let s_router = Arc::clone(&args.file_router);
    let s_cmd = args.commander.clone();
    let s_upd = args.updater.clone();
    let t_settings = thread::spawn(move || {
        run_settings_pump(
            args.ctrl,
            args.settings_rx,
            FakeRegistrar::new(),
            SettingsPumpDeps {
                file_router: s_router,
                toggles: args.toggles,
                search_tx: args.search_tx,
                commander: s_cmd,
                updater: s_upd,
            },
        );
    });
    let q_router = Arc::clone(&args.file_router);
    let q_upd = args.updater.clone();
    let t_search = thread::spawn(move || {
        run_search_pump(
            args.search_rx,
            args.provider,
            q_router,
            ProviderToggles::default(),
            q_upd,
        );
    });
    let dispatcher = ActionDispatcher::with_backends(
        Arc::new(NoopLaunch),
        Arc::new(NoopShell),
        Arc::new(FailClipboard),
        Some(args.win_catalog),
    );
    let t_dispatch = thread::spawn(move || {
        run_dispatch_pump(
            args.action_rx,
            dispatcher,
            args.commander,
            args.updater,
            args.settings_tx,
            Arc::new(move || {
                args.rescan_hits.fetch_add(1, Ordering::SeqCst);
            }),
        );
    });
    vec![t_dispatch, t_settings, t_search]
}

#[test]
fn resident_composition_searches_and_switches_windows_through_shared_catalog() {
    let h = ResidentHarness::spawn().expect("spawn resident harness");
    h.search_tx
        .as_ref()
        .expect("search_tx")
        .send(SearchMsg::Query {
            revision: Revision(1),
            raw: "roadmap".into(),
            scope: Scope::All,
        })
        .expect("send roadmap query");

    let win_item = loop {
        let PanelUpdate::Results { results, .. } = h
            .recv_panel(|u| {
                matches!(
                    u,
                    PanelUpdate::Results {
                        revision: Revision(1),
                        ..
                    }
                )
            })
            .expect("expected roadmap results")
        else {
            continue;
        };
        let has_app = results
            .groups
            .iter()
            .flat_map(|g| g.items.iter())
            .any(|i| i.kind == Kind::App);
        let win = results
            .groups
            .iter()
            .flat_map(|g| g.items.iter())
            .find(|i| i.kind == Kind::Window)
            .cloned();
        if has_app && let Some(item) = win {
            break item;
        }
    };

    h.action_tx
        .as_ref()
        .expect("action_tx")
        .send(ActionRequest {
            revision: Revision(1),
            action: ActionId::SwitchWindow,
            target: ActionTarget::Item {
                id: win_item.id,
                kind: win_item.kind,
                title: win_item.title,
                target: win_item.target,
            },
        })
        .expect("send switch");
    let deadline = Instant::now() + Duration::from_secs(2);
    while h
        .win_backend
        .activated
        .lock()
        .expect("activated")
        .is_empty()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        h.win_backend
            .activated
            .lock()
            .expect("activated")
            .as_slice(),
        &[WindowId(0xBEEF)]
    );
}

#[test]
fn resident_composition_applies_calculator_off_provider_toggle_live() {
    let h = ResidentHarness::spawn().expect("spawn resident harness");
    h.settings_tx
        .as_ref()
        .expect("settings_tx")
        .send(SettingsMsg::Command(WorkbenchCommand::ToggleProvider {
            provider: ProviderKind::Calculator,
            enabled: false,
        }))
        .expect("disable calc");
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.toggles.read().expect("toggles").calculator && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(30));

    h.search_tx
        .as_ref()
        .expect("search_tx")
        .send(SearchMsg::Query {
            revision: Revision(2),
            raw: "= 6 * 7".into(),
            scope: Scope::All,
        })
        .expect("send calc query");
    thread::sleep(Duration::from_millis(100));
    while let Ok(upd) = h.upd_rx.try_recv() {
        if let PanelUpdate::Results {
            revision: Revision(2),
            results,
        } = upd
        {
            assert!(
                results.answer.is_none(),
                "Calculator Off toggle must suppress calculator answers live"
            );
        }
    }
}

#[test]
fn resident_composition_routes_commands_exhaustively_probes_index_and_surfaces_errors() {
    let commands = builtin_command_candidates();
    assert!(
        !commands.iter().any(|c| matches!(
            c.target,
            Target::Command(Command::LockScreen | Command::SystemSettings)
        )),
        "unimplemented commands must not be shown in Wave 1 results"
    );

    let h = ResidentHarness::spawn().expect("spawn resident harness");

    // B8: RefreshIndexStatus probes Online(42) and immediately drops the pipe.
    h.settings_tx
        .as_ref()
        .expect("settings_tx")
        .send(SettingsMsg::Command(WorkbenchCommand::RefreshIndexStatus))
        .expect("refresh index");
    assert!(
        h.recv_host(|c| matches!(
            c,
            HostCommand::Workbench(WorkbenchUpdate::SyncSnapshot(s))
                if matches!(s.index_status, WorkbenchIndexStatus::Online { files: 42, .. })
        ))
        .is_some(),
        "RefreshIndexStatus must report Online(42)"
    );
    assert!(!h.file_router.index_client().is_connected());
    assert!(h.pipe_drops.load(Ordering::SeqCst) >= 1);

    // B5: CycleTheme persists Light theme; RescanFiles runs rescan; LockScreen surfaces unsupported.
    for cmd in [
        Command::CycleTheme,
        Command::RescanFiles,
        Command::LockScreen,
    ] {
        h.action_tx
            .as_ref()
            .expect("action_tx")
            .send(ActionRequest {
                revision: Revision(3),
                action: ActionId::RunCommand,
                target: ActionTarget::Item {
                    id: TargetId::for_command(cmd),
                    kind: Kind::Action,
                    title: cmd.key().into(),
                    target: Target::Command(cmd),
                },
            })
            .expect("send command");
    }
    assert!(
        h.recv_host(|c| matches!(
            c,
            HostCommand::AppearanceChanged(a) if a.choice == ThemeChoice::Light
        ))
        .is_some(),
        "CycleTheme must actually switch System -> Light"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.rescan_hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.rescan_hits.load(Ordering::SeqCst), 1);
    let unsupported = vane_ui::l10n::text("action-command-unsupported");
    assert!(
        h.recv_panel(|u| matches!(u, PanelUpdate::Notice(msg) if msg == &unsupported))
            .is_some(),
        "unsupported command must surface localized notice without silently dismissing"
    );
}

#[test]
fn resident_composition_surfaces_clipboard_write_failure_notice() {
    let h = ResidentHarness::spawn().expect("spawn resident harness");
    h.action_tx
        .as_ref()
        .expect("action_tx")
        .send(ActionRequest {
            revision: Revision(4),
            action: ActionId::CopyPath,
            target: ActionTarget::Item {
                id: TargetId::for_path(&h.note_file),
                kind: Kind::File,
                title: "roadmap.md".into(),
                target: Target::Path(h.note_file.clone()),
            },
        })
        .expect("send copy path");
    let clip_err = vane_ui::l10n::text("action-failed-clipboard");
    assert!(
        h.recv_panel(|u| matches!(u, PanelUpdate::Notice(msg) if msg == &clip_err))
            .is_some(),
        "clipboard write failure must surface localized failure notice"
    );
}
