//! Integration tests for F11: installed apps catalog, open-window switching, and typed launch.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use vane_app::catalog::apps::NoopShortcutResolver;
use vane_app::catalog::{
    AppCatalog, AppDiscoveryBackend, AppSource, CatalogProvider, LaunchBackend, LaunchError,
    LiveWindowState, OpenWindow, RawApp, SwitchError, WindowBackend, WindowCatalog, WindowIdentity,
    deduplicate_apps, launch_app, scan_start_menu_dir, switch_window, validate_aumid,
};
use vane_app::host::focus::FocusError;
use vane_app::search::SearchCoordinator;
use vane_core::query::{Scope, TargetId, WindowId};
use vane_core::rank::{Kind, Launch, Section, Target};

const WAIT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchCall {
    Shortcut(PathBuf),
    Program(PathBuf, Vec<String>),
    Aumid(String),
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct FakeLaunchBackend {
    calls: Mutex<Vec<LaunchCall>>,
}

impl FakeLaunchBackend {
    fn calls(&self) -> Vec<LaunchCall> {
        lock_unpoisoned(&self.calls).clone()
    }
}

impl LaunchBackend for FakeLaunchBackend {
    fn open_shortcut(&self, path: &Path) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.calls).push(LaunchCall::Shortcut(path.to_path_buf()));
        Ok(())
    }

    fn open_program(&self, program: &Path, args: &[String]) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.calls)
            .push(LaunchCall::Program(program.to_path_buf(), args.to_vec()));
        Ok(())
    }

    fn activate_aumid(&self, aumid: &str) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.calls).push(LaunchCall::Aumid(aumid.to_owned()));
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowOp {
    Inspect(WindowId),
    Restore(WindowId),
    Activate(WindowId),
}

struct FakeWindowBackend {
    snapshot_rows: Mutex<Vec<OpenWindow>>,
    live_windows: Mutex<HashMap<WindowId, LiveWindowState>>,
    activate_result: Mutex<Result<(), FocusError>>,
    ops: Mutex<Vec<WindowOp>>,
    enum_threads: Mutex<Vec<ThreadId>>,
}

impl FakeWindowBackend {
    fn new(
        snapshot_rows: Vec<OpenWindow>,
        live_windows: HashMap<WindowId, LiveWindowState>,
    ) -> Self {
        Self {
            snapshot_rows: Mutex::new(snapshot_rows),
            live_windows: Mutex::new(live_windows),
            activate_result: Mutex::new(Ok(())),
            ops: Mutex::new(Vec::new()),
            enum_threads: Mutex::new(Vec::new()),
        }
    }

    fn set_activate_result(&self, result: Result<(), FocusError>) {
        *lock_unpoisoned(&self.activate_result) = result;
    }

    fn set_live(&self, hwnd: WindowId, state: Option<LiveWindowState>) {
        let mut live = lock_unpoisoned(&self.live_windows);
        match state {
            Some(entry) => {
                live.insert(hwnd, entry);
            }
            None => {
                live.remove(&hwnd);
            }
        }
    }

    fn ops(&self) -> Vec<WindowOp> {
        lock_unpoisoned(&self.ops).clone()
    }

    fn enum_threads(&self) -> Vec<ThreadId> {
        lock_unpoisoned(&self.enum_threads).clone()
    }
}

impl WindowBackend for FakeWindowBackend {
    fn enumerate_windows(&self, _exclude_pid: u32) -> Vec<OpenWindow> {
        lock_unpoisoned(&self.enum_threads).push(thread::current().id());
        lock_unpoisoned(&self.snapshot_rows).clone()
    }

    fn inspect_window(&self, hwnd: WindowId) -> Option<LiveWindowState> {
        lock_unpoisoned(&self.ops).push(WindowOp::Inspect(hwnd));
        lock_unpoisoned(&self.live_windows).get(&hwnd).cloned()
    }

    fn restore_minimized(&self, hwnd: WindowId) -> Result<(), SwitchError> {
        lock_unpoisoned(&self.ops).push(WindowOp::Restore(hwnd));
        if let Some(live) = lock_unpoisoned(&self.live_windows).get_mut(&hwnd) {
            live.minimized = false;
        }
        Ok(())
    }

    fn activate_window(&self, hwnd: WindowId) -> Result<(), FocusError> {
        lock_unpoisoned(&self.ops).push(WindowOp::Activate(hwnd));
        *lock_unpoisoned(&self.activate_result)
    }
}

struct FakeAppDiscovery {
    apps: Mutex<Vec<RawApp>>,
    threads: Mutex<Vec<ThreadId>>,
}

impl FakeAppDiscovery {
    fn new(apps: Vec<RawApp>) -> Self {
        Self {
            apps: Mutex::new(apps),
            threads: Mutex::new(Vec::new()),
        }
    }

    fn threads(&self) -> Vec<ThreadId> {
        lock_unpoisoned(&self.threads).clone()
    }
}

impl AppDiscoveryBackend for FakeAppDiscovery {
    fn discover(&self) -> Vec<RawApp> {
        lock_unpoisoned(&self.threads).push(thread::current().id());
        lock_unpoisoned(&self.apps).clone()
    }
}

fn sample_window(hwnd: u64, pid: u32, start_ticks: u64, image: &str, title: &str) -> OpenWindow {
    OpenWindow {
        identity: WindowIdentity {
            hwnd: WindowId(hwnd),
            pid,
            process_start_ticks: Some(start_ticks),
            process_image: Some(image.to_owned()),
        },
        title: title.to_owned(),
        app_name: Path::new(image)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

fn raw_shortcut(
    name: &str,
    detail: &str,
    keywords: &str,
    lnk: &str,
    target: &str,
    source: AppSource,
) -> RawApp {
    RawApp {
        name: name.to_owned(),
        detail: detail.to_owned(),
        keywords: keywords.to_owned(),
        launch: Launch::Shortcut(PathBuf::from(lnk)),
        resolved_target: Some(PathBuf::from(target)),
        target_args: None,
        aumid: None,
        source,
    }
}

fn raw_uwp(name: &str, detail: &str, keywords: &str, aumid: &str, source: AppSource) -> RawApp {
    RawApp {
        name: name.to_owned(),
        detail: detail.to_owned(),
        keywords: keywords.to_owned(),
        launch: Launch::AppUserModelId(aumid.to_owned()),
        resolved_target: None,
        target_args: None,
        aumid: Some(aumid.to_owned()),
        source,
    }
}

fn dedup_fixture_apps() -> Vec<RawApp> {
    vec![
        raw_shortcut(
            "Code Editor",
            "Dev",
            "ide",
            r"C:\ProgramData\Start\Code.lnk",
            r"C:\Tools\Editor\editor.exe",
            AppSource::StartMenuCommon,
        ),
        raw_shortcut(
            "Editor",
            "Personal",
            "text",
            r"C:\Users\admin\Start\Editor.lnk",
            r"\\?\c:/tools/editor/EDITOR.EXE",
            AppSource::StartMenuUser,
        ),
        raw_uwp(
            "Calculator",
            "App",
            "math",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            AppSource::AppsFolder,
        ),
        raw_uwp(
            "Windows Calculator",
            "Accessories",
            "calc",
            "microsoft.windowscalculator_8wekyb3d8bbwe!app",
            AppSource::StartMenuCommon,
        ),
        raw_shortcut(
            "Notes",
            "Win32",
            "markdown",
            r"C:\Users\admin\Start\Notes.lnk",
            r"C:\Tools\Notes\notes.exe",
            AppSource::StartMenuUser,
        ),
        raw_uwp(
            "Notes",
            "Store",
            "sticky",
            "Contoso.Notes_8wekyb3d8bbwe!App",
            AppSource::AppsFolder,
        ),
        raw_shortcut(
            "Uninstall Editor",
            "Dev",
            "",
            r"C:\ProgramData\Start\Uninstall.lnk",
            r"C:\Tools\Editor\unins.exe",
            AppSource::StartMenuCommon,
        ),
    ]
}

#[test]
fn catalog_switch_duplicate_apps_dedup_by_stable_identity_keeps_distinct_same_names() {
    let raw = dedup_fixture_apps();

    let forward = deduplicate_apps(raw.clone());
    let mut reversed_input = raw;
    reversed_input.reverse();
    let reversed = deduplicate_apps(reversed_input);

    assert_eq!(
        forward, reversed,
        "deduplication and ordering must be deterministic across input permutations"
    );
    assert_eq!(
        forward.len(),
        4,
        "expected 4 unique apps (Calculator, Editor, Notes Win32, Notes UWP)"
    );

    let editor = forward
        .iter()
        .find(|app| app.identity == "target:c:/tools/editor/editor.exe")
        .expect("editor entry present");
    assert_eq!(
        editor.name, "Editor",
        "StartMenuUser display name wins over StartMenuCommon"
    );
    assert!(
        editor.keywords.to_ascii_lowercase().contains("code")
            && editor.keywords.to_ascii_lowercase().contains("ide"),
        "duplicate alias name and keywords merge onto winner"
    );

    let notes_entries: Vec<_> = forward.iter().filter(|app| app.name == "Notes").collect();
    assert_eq!(
        notes_entries.len(),
        2,
        "distinct apps sharing display name must both remain present"
    );
    assert_ne!(
        notes_entries[0].id, notes_entries[1].id,
        "distinct apps sharing a display name must have distinct stable TargetIds"
    );
    let candidate = notes_entries[0].to_candidate();
    assert_eq!(candidate.section, Section::Apps);
    assert_eq!(candidate.kind, Kind::App);
    assert_eq!(candidate.id, notes_entries[0].id);
}

#[test]
fn catalog_switch_start_menu_scan_skips_uninstallers_and_runs_discovery_off_caller_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let programs = dir.path().join("Programs");
    fs::create_dir_all(programs.join("Tools")).expect("create tools dir");
    fs::write(programs.join("Tools").join("Terminal.lnk"), b"lnk").expect("write terminal lnk");
    fs::write(programs.join("Uninstall Terminal.lnk"), b"lnk").expect("write uninstaller lnk");
    fs::write(programs.join("readme.txt"), b"ignore").expect("write non-lnk");

    let mut scanned = Vec::new();
    scan_start_menu_dir(
        &programs,
        AppSource::StartMenuUser,
        &NoopShortcutResolver,
        &mut scanned,
    );
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].name, "Terminal");
    assert_eq!(scanned[0].detail, "Tools");

    let caller_tid = thread::current().id();
    let backend = Arc::new(FakeAppDiscovery::new(scanned));
    let catalog = AppCatalog::with_backend(backend.clone()).expect("spawn app catalog");
    assert!(catalog.refresh_blocking(WAIT_TIMEOUT));

    let worker_threads = backend.threads();
    assert_eq!(worker_threads.len(), 1);
    assert_ne!(
        worker_threads[0], caller_tid,
        "app discovery must run on a dedicated background worker thread"
    );

    let hits = catalog.find("term", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Terminal");
    assert!(matches!(hits[0].target, Target::App(Launch::Shortcut(_))));
}

#[test]
fn catalog_switch_missing_launch_target_and_invalid_aumid_return_typed_errors_without_calling_backend()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = FakeLaunchBackend::default();

    let missing_lnk = dir.path().join("does-not-exist.lnk");
    assert_eq!(
        launch_app(&Launch::Shortcut(missing_lnk.clone()), &backend),
        Err(LaunchError::MissingTarget(missing_lnk))
    );

    let missing_exe = dir.path().join("missing.exe");
    assert_eq!(
        launch_app(
            &Launch::Program {
                program: missing_exe.clone(),
                args: vec!["--flag".to_owned()],
            },
            &backend
        ),
        Err(LaunchError::MissingTarget(missing_exe))
    );

    for bad_aumid in [
        "",
        "   ",
        "Microsoft.App_8wekyb3d8bbwe!App & calc.exe",
        "Microsoft.App_8wekyb3d8bbwe!App;whoami",
        "..\\evil.exe",
        "Vendor/App!Main",
        "Vendor\\App!Main",
        "!OnlyAppId",
        "OnlyFamily!",
        "Too!Many!Bangs",
        "\"Quoted\"!App",
        &"a".repeat(300),
    ] {
        assert!(
            matches!(
                launch_app(&Launch::AppUserModelId(bad_aumid.to_owned()), &backend),
                Err(LaunchError::InvalidAumid(_))
            ),
            "expected InvalidAumid for {bad_aumid:?}"
        );
    }

    assert!(
        backend.calls().is_empty(),
        "backend must never be invoked for missing targets or invalid AUMIDs"
    );

    let real_lnk = dir.path().join("Notes.lnk");
    fs::write(&real_lnk, b"lnk").expect("write real lnk");
    assert_eq!(
        launch_app(&Launch::Shortcut(real_lnk.clone()), &backend),
        Ok(())
    );

    let valid_aumid = "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";
    assert_eq!(validate_aumid(valid_aumid), Ok(valid_aumid));
    assert_eq!(
        launch_app(&Launch::AppUserModelId(valid_aumid.to_owned()), &backend),
        Ok(())
    );

    assert_eq!(
        backend.calls(),
        vec![
            LaunchCall::Shortcut(real_lnk),
            LaunchCall::Aumid(valid_aumid.to_owned()),
        ]
    );
}

#[test]
fn catalog_switch_closed_hwnd_returns_typed_error_and_never_activates() {
    let hwnd = WindowId(0x1001);
    let target = sample_window(hwnd.0, 4200, 99_000, "c:/apps/notes.exe", "Notes");
    let backend = Arc::new(FakeWindowBackend::new(vec![target.clone()], HashMap::new()));

    let catalog = WindowCatalog::with_backend(backend.clone(), 9999).expect("spawn window catalog");
    assert!(catalog.refresh_blocking(WAIT_TIMEOUT));

    assert_eq!(
        catalog.switch_by_id(&target.id()),
        Err(SwitchError::WindowClosed { hwnd })
    );
    assert_eq!(
        backend.ops(),
        vec![WindowOp::Inspect(hwnd)],
        "closed HWND must fail on live inspect without calling restore or activate"
    );

    let zero_identity = WindowIdentity {
        hwnd: WindowId(0),
        pid: 4200,
        process_start_ticks: Some(1),
        process_image: Some("c:/apps/notes.exe".to_owned()),
    };
    assert_eq!(
        switch_window(&zero_identity, backend.as_ref()),
        Err(SwitchError::WindowClosed { hwnd: WindowId(0) })
    );
}

#[test]
fn catalog_switch_recycled_hwnd_with_mismatched_pid_or_process_identity_is_rejected() {
    let hwnd = WindowId(0x2002);
    let snapshot_win = sample_window(hwnd.0, 1000, 50_000, "c:/apps/editor.exe", "Editor");

    // Case 1: HWND recycled by a different PID.
    let mut live = HashMap::new();
    live.insert(
        hwnd,
        LiveWindowState {
            pid: 2000,
            process_start_ticks: Some(80_000),
            process_image: Some("c:/apps/banking.exe".to_owned()),
            minimized: false,
        },
    );
    let backend = Arc::new(FakeWindowBackend::new(vec![snapshot_win.clone()], live));
    assert_eq!(
        switch_window(&snapshot_win.identity, backend.as_ref()),
        Err(SwitchError::IdentityMismatch {
            hwnd,
            expected_pid: 1000,
            actual_pid: 2000,
        })
    );
    assert_eq!(
        backend.ops(),
        vec![WindowOp::Inspect(hwnd)],
        "mismatched PID must never restore or activate the recycled window"
    );

    // Case 2: Both HWND and PID were recycled by a newer process instance.
    backend.set_live(
        hwnd,
        Some(LiveWindowState {
            pid: 1000,
            process_start_ticks: Some(99_999),
            process_image: Some("c:/apps/other.exe".to_owned()),
            minimized: true,
        }),
    );
    assert_eq!(
        switch_window(&snapshot_win.identity, backend.as_ref()),
        Err(SwitchError::IdentityMismatch {
            hwnd,
            expected_pid: 1000,
            actual_pid: 1000,
        })
    );
    assert!(
        !backend
            .ops()
            .iter()
            .any(|op| matches!(op, WindowOp::Restore(_) | WindowOp::Activate(_))),
        "recycled PID + HWND with different start ticks/image must never restore or activate"
    );
}

#[test]
fn catalog_switch_minimized_window_restores_before_focus_activation_and_omits_own_windows() {
    let own_pid = 7777;
    let excluded_hwnd = WindowId(0x3001);
    let target_hwnd = WindowId(0x3002);

    let own_win = sample_window(0x3000, own_pid, 10, "c:/apps/vane.exe", "Vane");
    let excluded_win = sample_window(excluded_hwnd.0, 5000, 11, "c:/apps/aux.exe", "Auxiliary");
    let target_win = sample_window(target_hwnd.0, 5001, 12, "c:/apps/docs.exe", "Design Spec");

    let mut live = HashMap::new();
    live.insert(
        target_hwnd,
        LiveWindowState {
            pid: 5001,
            process_start_ticks: Some(12),
            process_image: Some("c:/apps/docs.exe".to_owned()),
            minimized: true,
        },
    );

    let caller_tid = thread::current().id();
    let backend = Arc::new(FakeWindowBackend::new(
        vec![own_win, excluded_win, target_win.clone()],
        live,
    ));
    let catalog =
        WindowCatalog::with_backend(backend.clone(), own_pid).expect("spawn window catalog");
    catalog.exclude_window(excluded_hwnd);
    assert!(catalog.refresh_blocking(WAIT_TIMEOUT));

    let enum_threads = backend.enum_threads();
    assert_eq!(enum_threads.len(), 1);
    assert_ne!(
        enum_threads[0], caller_tid,
        "window enumeration must execute off the caller/UI thread"
    );

    let snap = catalog.snapshot();
    assert_eq!(
        snap.len(),
        1,
        "own PID and excluded HWNDs must be omitted from snapshot"
    );
    assert_eq!(snap[0].identity.hwnd, target_hwnd);

    assert_eq!(catalog.switch_by_id(&target_win.id()), Ok(()));
    let ops = backend.ops();
    let restore_pos = ops
        .iter()
        .position(|op| *op == WindowOp::Restore(target_hwnd))
        .expect("minimized window must be restored");
    let activate_pos = ops
        .iter()
        .position(|op| *op == WindowOp::Activate(target_hwnd))
        .expect("restored window must be activated");
    assert!(
        restore_pos < activate_pos,
        "ShowWindow(SW_RESTORE) must happen strictly before focus activation: {ops:?}"
    );
}

#[test]
fn catalog_switch_denied_foreground_activation_propagates_cleanly_to_caller() {
    let hwnd = WindowId(0x4004);
    let win = sample_window(hwnd.0, 6100, 77_000, "c:/apps/elevated.exe", "Admin Tool");
    let mut live = HashMap::new();
    live.insert(
        hwnd,
        LiveWindowState {
            pid: 6100,
            process_start_ticks: Some(77_000),
            process_image: Some("c:/apps/elevated.exe".to_owned()),
            minimized: false,
        },
    );

    let backend = Arc::new(FakeWindowBackend::new(vec![win.clone()], live));
    backend.set_activate_result(Err(FocusError::ActivationDenied));

    let catalog = WindowCatalog::with_backend(backend.clone(), 9999).expect("spawn window catalog");
    assert!(catalog.refresh_blocking(WAIT_TIMEOUT));

    assert_eq!(
        catalog.switch_by_id(&win.id()),
        Err(SwitchError::Focus(FocusError::ActivationDenied))
    );
    assert_eq!(
        backend.ops(),
        vec![WindowOp::Inspect(hwnd), WindowOp::Activate(hwnd)],
        "non-minimized window must not call restore and must propagate FocusError::ActivationDenied"
    );
}

#[test]
fn catalog_switch_catalog_provider_streams_apps_and_open_windows_into_search_coordinator() {
    let apps_backend = Arc::new(FakeAppDiscovery::new(vec![RawApp {
        name: "Terminal".to_owned(),
        detail: "App".to_owned(),
        keywords: "shell".to_owned(),
        launch: Launch::AppUserModelId("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".to_owned()),
        resolved_target: None,
        target_args: None,
        aumid: Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".to_owned()),
        source: AppSource::AppsFolder,
    }]));
    let app_catalog = Arc::new(AppCatalog::with_backend(apps_backend).expect("spawn app catalog"));
    assert!(app_catalog.refresh_blocking(WAIT_TIMEOUT));

    let win = sample_window(
        0x5005,
        8800,
        12_345,
        "c:/apps/terminal.exe",
        "Terminal - Workspace",
    );
    let win_backend = Arc::new(FakeWindowBackend::new(vec![win.clone()], HashMap::new()));
    let win_catalog =
        Arc::new(WindowCatalog::with_backend(win_backend, 9999).expect("spawn window catalog"));
    assert!(win_catalog.refresh_blocking(WAIT_TIMEOUT));

    let provider = Arc::new(CatalogProvider::new(app_catalog, win_catalog));
    let mut coordinator = SearchCoordinator::new(provider).expect("spawn coordinator");
    let _ = coordinator.submit("terminal", Scope::All);
    assert!(coordinator.wait_settled(WAIT_TIMEOUT));

    assert_eq!(coordinator.found().apps.len(), 1);
    assert_eq!(coordinator.found().apps[0].title, "Terminal");
    assert_eq!(coordinator.found().windows.len(), 1);
    assert_eq!(
        coordinator.found().windows[0].id,
        TargetId::for_window(win.identity.hwnd)
    );
}
