//! Integration contract tests for `CF_HDROP` / `CF_UNICODETEXT` clipboard encoding
//! and shared Enter/drawer action dispatch (`cargo test --workspace --locked actions_drawer`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tempfile::TempDir;
use vane_app::catalog::launch::{LaunchBackend, LaunchError};
use vane_app::catalog::windows::{
    LiveWindowState, OpenWindow, SwitchError, WindowBackend, WindowCatalog, WindowIdentity,
};
use vane_app::clipboard::{
    ClipboardError, ClipboardSessionOps, ClipboardWriter, DROPFILES_HEADER_SIZE,
    MAX_CLIPBOARD_BYTES, encode_cf_hdrop, encode_cf_unicodetext, write_clipboard_with_ops,
};
use vane_app::dispatch::{ActionDispatcher, DispatchError, DispatchOutcome, ShellOpenBackend};
use vane_app::host::focus::FocusError;
use vane_core::actions::{ActionId, ActionRequest, ActionTarget};
use vane_core::instant::{Answer, AnswerKind};
use vane_core::query::{Command, Revision, TargetId, WindowId, WindowTarget};
use vane_core::rank::{Kind, Launch, Target};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct FakeLaunch {
    shortcuts: Mutex<Vec<PathBuf>>,
    programs: Mutex<Vec<(PathBuf, Vec<String>)>>,
    aumids: Mutex<Vec<String>>,
}

impl LaunchBackend for FakeLaunch {
    fn open_shortcut(&self, path: &Path) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.shortcuts).push(path.to_path_buf());
        Ok(())
    }

    fn open_program(&self, program: &Path, args: &[String]) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.programs).push((program.to_path_buf(), args.to_vec()));
        Ok(())
    }

    fn activate_aumid(&self, aumid: &str) -> Result<(), LaunchError> {
        lock_unpoisoned(&self.aumids).push(aumid.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct FakeShell {
    opened: Mutex<Vec<PathBuf>>,
    revealed: Mutex<Vec<PathBuf>>,
}

impl ShellOpenBackend for FakeShell {
    fn open_path(&self, path: &Path) -> Result<(), DispatchError> {
        lock_unpoisoned(&self.opened).push(path.to_path_buf());
        Ok(())
    }

    fn reveal_path(&self, path: &Path) -> Result<(), DispatchError> {
        lock_unpoisoned(&self.revealed).push(path.to_path_buf());
        Ok(())
    }
}

#[derive(Default)]
struct FakeClipboard {
    texts: Mutex<Vec<String>>,
    files: Mutex<Vec<Vec<PathBuf>>>,
}

impl ClipboardWriter for FakeClipboard {
    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        let _ = encode_cf_unicodetext(text)?;
        lock_unpoisoned(&self.texts).push(text.to_owned());
        Ok(())
    }

    fn write_files(&self, paths: &[PathBuf]) -> Result<(), ClipboardError> {
        let _ = encode_cf_hdrop(paths)?;
        lock_unpoisoned(&self.files).push(paths.to_vec());
        Ok(())
    }
}

struct FakeWindows {
    entries: Mutex<Vec<OpenWindow>>,
    live_pid: Mutex<u32>,
    activated: Mutex<Vec<WindowId>>,
}

impl FakeWindows {
    fn new(entry: OpenWindow) -> Self {
        let pid = entry.identity.pid;
        Self {
            entries: Mutex::new(vec![entry]),
            live_pid: Mutex::new(pid),
            activated: Mutex::new(Vec::new()),
        }
    }
}

impl WindowBackend for FakeWindows {
    fn enumerate_windows(&self, _exclude_pid: u32) -> Vec<OpenWindow> {
        lock_unpoisoned(&self.entries).clone()
    }

    fn inspect_window(&self, hwnd: WindowId) -> Option<LiveWindowState> {
        let entry = lock_unpoisoned(&self.entries)
            .iter()
            .find(|win| win.identity.hwnd == hwnd)
            .cloned()?;
        let pid = *lock_unpoisoned(&self.live_pid);
        Some(LiveWindowState {
            pid,
            process_start_ticks: entry.identity.process_start_ticks,
            process_image: entry.identity.process_image,
            minimized: false,
        })
    }

    fn restore_minimized(&self, _hwnd: WindowId) -> Result<(), SwitchError> {
        Ok(())
    }

    fn activate_window(&self, hwnd: WindowId) -> Result<(), FocusError> {
        lock_unpoisoned(&self.activated).push(hwnd);
        Ok(())
    }
}

fn decode_utf16_le(bytes: &[u8]) -> Vec<u16> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    assert!(
        remainder.is_empty(),
        "UTF-16LE buffer must have even length"
    );
    chunks
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect()
}

struct DispatchHarness {
    dispatcher: ActionDispatcher,
    catalog: Arc<WindowCatalog>,
    launch: Arc<FakeLaunch>,
    shell: Arc<FakeShell>,
    clipboard: Arc<FakeClipboard>,
    windows: Arc<FakeWindows>,
    win_identity: WindowIdentity,
}

fn build_dispatch_harness() -> std::io::Result<DispatchHarness> {
    let win_identity = WindowIdentity {
        hwnd: WindowId(4096),
        pid: 777,
        process_start_ticks: Some(99_001),
        process_image: Some("c:/apps/notes.exe".into()),
    };
    let windows = Arc::new(FakeWindows::new(OpenWindow {
        identity: win_identity.clone(),
        title: "Design Notes".into(),
        app_name: "notes".into(),
    }));
    let catalog = Arc::new(WindowCatalog::with_backend(
        Arc::clone(&windows) as Arc<dyn WindowBackend>,
        1,
    )?);
    assert!(catalog.refresh_blocking(Duration::from_secs(2)));

    let launch = Arc::new(FakeLaunch::default());
    let shell = Arc::new(FakeShell::default());
    let clipboard = Arc::new(FakeClipboard::default());
    let dispatcher = ActionDispatcher::with_backends(
        Arc::clone(&launch) as Arc<dyn LaunchBackend>,
        Arc::clone(&shell) as Arc<dyn ShellOpenBackend>,
        Arc::clone(&clipboard) as Arc<dyn ClipboardWriter>,
        Some(Arc::clone(&catalog)),
    );
    Ok(DispatchHarness {
        dispatcher,
        catalog,
        launch,
        shell,
        clipboard,
        windows,
        win_identity,
    })
}

#[test]
fn actions_drawer_cf_hdrop_dropfiles_binary_encoding_and_validation() {
    let long_segment = "a".repeat(280);
    let unicode_path = PathBuf::from(format!(
        r"C:\Users\admin\Café 東京 🦀\{long_segment}\spec.md"
    ));
    let second_path = PathBuf::from(r"C:\Projects\vane\README.md");

    let buffer = encode_cf_hdrop(&[unicode_path.clone(), second_path.clone()])
        .expect("CF_HDROP buffer should encode cleanly");

    assert!(buffer.len() > DROPFILES_HEADER_SIZE);
    let p_files = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    let pt_x = i32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
    let pt_y = i32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]);
    let f_nc = i32::from_le_bytes([buffer[12], buffer[13], buffer[14], buffer[15]]);
    let f_wide = i32::from_le_bytes([buffer[16], buffer[17], buffer[18], buffer[19]]);
    assert_eq!(p_files, 20);
    assert_eq!((pt_x, pt_y), (0, 0));
    assert_eq!(f_nc, 0);
    assert_eq!(f_wide, 1);

    let units = decode_utf16_le(&buffer[DROPFILES_HEADER_SIZE..]);
    assert!(units.len() >= 2);
    assert_eq!(units[units.len() - 2], 0, "first trailing NUL missing");
    assert_eq!(units[units.len() - 1], 0, "double-NUL terminator missing");

    let decoded_paths: Vec<String> = units[..units.len() - 1]
        .split(|&u| u == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf16(slice).expect("valid UTF-16 path"))
        .collect();
    assert_eq!(
        decoded_paths,
        vec![
            unicode_path.to_string_lossy().into_owned(),
            second_path.to_string_lossy().into_owned(),
        ]
    );

    assert_eq!(encode_cf_hdrop(&[]), Err(ClipboardError::EmptyFileList));
    assert!(matches!(
        encode_cf_hdrop(&[PathBuf::new()]),
        Err(ClipboardError::InvalidPath(_))
    ));
    assert!(matches!(
        encode_cf_hdrop(&[PathBuf::from("bad\0path.txt")]),
        Err(ClipboardError::InvalidPath(_))
    ));
}

fn decode_hdrop_paths(buffer: &[u8]) -> Vec<String> {
    let units = decode_utf16_le(&buffer[DROPFILES_HEADER_SIZE..]);
    units[..units.len() - 1]
        .split(|&u| u == 0)
        .filter(|slice| !slice.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[test]
fn actions_drawer_cf_hdrop_strips_verbatim_prefix_for_disk_and_unc_paths() {
    let buffer = encode_cf_hdrop(&[
        PathBuf::from(r"\\?\C:\Users\admin\report.txt"),
        PathBuf::from(r"\\?\UNC\fileserver\share\docs\b.txt"),
        PathBuf::from(r"D:\plain\kept.txt"),
    ])
    .expect("CF_HDROP buffer should encode");
    assert_eq!(
        decode_hdrop_paths(&buffer),
        vec![
            r"C:\Users\admin\report.txt".to_owned(),
            r"\\fileserver\share\docs\b.txt".to_owned(),
            r"D:\plain\kept.txt".to_owned(),
        ],
        "DROPFILES must never carry the verbatim prefix Explorer rejects"
    );
}

#[test]
fn actions_drawer_copy_path_strips_verbatim_prefix() {
    let harness = build_dispatch_harness().expect("dispatch harness");
    for (raw, expected_text) in [
        (
            r"\\?\C:\Users\admin\report.txt",
            r"C:\Users\admin\report.txt",
        ),
        (
            r"\\?\UNC\fileserver\share\docs\b.txt",
            r"\\fileserver\share\docs\b.txt",
        ),
    ] {
        let path = PathBuf::from(raw);
        let target = ActionTarget::Item {
            id: TargetId::for_path(&path),
            kind: Kind::File,
            title: "report.txt".into(),
            target: Target::Path(path),
        };
        let out = harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(1),
                action: ActionId::CopyPath,
                target,
            })
            .expect("copy path succeeds");
        assert_eq!(
            out,
            DispatchOutcome::Copied {
                notice_l10n_key: "action-copied-path"
            }
        );
        assert_eq!(
            lock_unpoisoned(&harness.clipboard.texts)
                .last()
                .map(String::as_str),
            Some(expected_text),
            "Copy path must put the plain Win32 path on CF_UNICODETEXT"
        );
    }
}

#[test]
fn actions_drawer_cf_unicodetext_encoding_and_nul_rejection() {
    let text = "42 · Café 東京 🦀";
    let encoded = encode_cf_unicodetext(text).expect("CF_UNICODETEXT should encode");
    let units = decode_utf16_le(&encoded);
    assert_eq!(units.last(), Some(&0));
    assert_eq!(
        String::from_utf16(&units[..units.len() - 1]).expect("valid UTF-16"),
        text
    );

    let empty = encode_cf_unicodetext("").expect("empty string encodes single NUL");
    assert_eq!(empty, vec![0, 0]);
    assert_eq!(
        encode_cf_unicodetext("bad\0text"),
        Err(ClipboardError::InvalidText)
    );
}

#[test]
fn actions_drawer_shared_dispatch_routes_files_and_apps() {
    let dir = TempDir::new().expect("temp dir");
    let doc = dir.path().join("notes.md");
    fs::write(&doc, "hello world").expect("write doc");
    let shortcut = dir.path().join("Editor.lnk");
    fs::write(&shortcut, "lnk").expect("write shortcut");

    let harness = build_dispatch_harness().expect("dispatch harness");
    let file_target = ActionTarget::Item {
        id: TargetId::for_path(&doc),
        kind: Kind::File,
        title: "notes.md".into(),
        target: Target::Path(doc.clone()),
    };
    for (action, expected) in [
        (ActionId::Open, DispatchOutcome::Dismiss),
        (ActionId::RevealInFolder, DispatchOutcome::Dismiss),
        (
            ActionId::CopyPath,
            DispatchOutcome::Copied {
                notice_l10n_key: "action-copied-path",
            },
        ),
        (
            ActionId::CopyFile,
            DispatchOutcome::Copied {
                notice_l10n_key: "action-copied-file",
            },
        ),
    ] {
        let out = harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(1),
                action,
                target: file_target.clone(),
            })
            .expect("file action should succeed");
        assert_eq!(out, expected);
    }
    assert_eq!(
        lock_unpoisoned(&harness.shell.opened).as_slice(),
        std::slice::from_ref(&doc)
    );
    assert_eq!(
        lock_unpoisoned(&harness.shell.revealed).as_slice(),
        std::slice::from_ref(&doc)
    );
    assert_eq!(
        lock_unpoisoned(&harness.clipboard.files).as_slice(),
        &[vec![doc]]
    );

    assert_eq!(
        harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(2),
                action: ActionId::Launch,
                target: ActionTarget::Item {
                    id: TargetId::for_app("editor"),
                    kind: Kind::App,
                    title: "Editor".into(),
                    target: Target::App(Launch::Shortcut(shortcut.clone())),
                },
            })
            .expect("shortcut launch"),
        DispatchOutcome::Dismiss
    );
    assert_eq!(
        lock_unpoisoned(&harness.launch.shortcuts).as_slice(),
        &[shortcut]
    );
}

#[test]
fn actions_drawer_shared_dispatch_switches_windows_and_rejects_recycled_or_invalid() {
    let harness = build_dispatch_harness().expect("dispatch harness");
    let win_id = TargetId::for_window(harness.win_identity.hwnd);
    let live_target = harness
        .catalog
        .lookup_target(&win_id)
        .expect("live window target with lifetime token");
    assert_ne!(live_target.token, 0);
    let window_target = ActionTarget::Item {
        id: win_id.clone(),
        kind: Kind::Window,
        title: "Design Notes".into(),
        target: Target::Window(live_target),
    };
    assert_eq!(
        harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(3),
                action: ActionId::SwitchWindow,
                target: window_target.clone(),
            })
            .expect("window switch"),
        DispatchOutcome::Dismiss
    );
    assert_eq!(
        lock_unpoisoned(&harness.windows.activated).as_slice(),
        &[harness.win_identity.hwnd]
    );

    // Handle-only WindowTarget without catalog lifetime token fails closed.
    let untracked = harness.dispatcher.dispatch(&ActionRequest {
        revision: Revision(3),
        action: ActionId::SwitchWindow,
        target: ActionTarget::Item {
            id: win_id,
            kind: Kind::Window,
            title: "Design Notes".into(),
            target: Target::Window(WindowTarget::from_hwnd(harness.win_identity.hwnd)),
        },
    });
    assert!(matches!(
        untracked,
        Err(DispatchError::WindowSwitch(
            SwitchError::WindowClosed { .. }
        ))
    ));

    *lock_unpoisoned(&harness.windows.live_pid) = 888;
    let recycled = harness.dispatcher.dispatch(&ActionRequest {
        revision: Revision(3),
        action: ActionId::SwitchWindow,
        target: window_target.clone(),
    });
    assert!(matches!(
        recycled,
        Err(DispatchError::WindowSwitch(
            SwitchError::IdentityMismatch { .. }
        ))
    ));

    let invalid = harness.dispatcher.dispatch(&ActionRequest {
        revision: Revision(3),
        action: ActionId::CopyFile,
        target: window_target,
    });
    assert_eq!(
        invalid,
        Err(DispatchError::InvalidActionForTarget {
            action: ActionId::CopyFile
        })
    );
}

#[test]
fn actions_drawer_recycled_hwnd_across_catalog_refresh_is_rejected() {
    let harness = build_dispatch_harness().expect("dispatch harness");
    let catalog = harness.catalog.clone();
    let initial_candidate = catalog
        .candidates()
        .into_iter()
        .next()
        .expect("initial window candidate");

    // Simulate Window A closing and Window B recycling the same HWND before a catalog refresh.
    let replacement = OpenWindow {
        identity: WindowIdentity {
            hwnd: harness.win_identity.hwnd,
            pid: 999,
            process_start_ticks: Some(250_000),
            process_image: Some("c:/apps/banking.exe".into()),
        },
        title: "Online Banking".into(),
        app_name: "banking".into(),
    };
    *lock_unpoisoned(&harness.windows.entries) = vec![replacement];
    *lock_unpoisoned(&harness.windows.live_pid) = 999;
    assert!(catalog.refresh_blocking(Duration::from_secs(2)));

    // Dispatching the stale request captured for Window A MUST fail even after catalog refresh!
    let request = ActionRequest {
        revision: Revision(3),
        action: ActionId::SwitchWindow,
        target: ActionTarget::Item {
            id: initial_candidate.id,
            kind: initial_candidate.kind,
            title: initial_candidate.title,
            target: initial_candidate.target,
        },
    };
    let res = harness.dispatcher.dispatch(&request);
    assert!(
        res.is_err(),
        "recycled HWND after catalog refresh must be rejected, got {res:?}"
    );
    assert!(
        lock_unpoisoned(&harness.windows.activated).is_empty(),
        "recycled replacement window must never be activated"
    );
}

#[test]
fn actions_drawer_shared_dispatch_copies_answers_and_runs_commands() {
    let harness = build_dispatch_harness().expect("dispatch harness");
    let answer = Answer {
        kind: AnswerKind::Math,
        input: "12 * 12".into(),
        result: "144".into(),
        copy: "144".into(),
        alternates: Vec::new(),
    };
    assert_eq!(
        harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(4),
                action: ActionId::CopyEquation,
                target: ActionTarget::Answer(answer),
            })
            .expect("copy equation"),
        DispatchOutcome::Copied {
            notice_l10n_key: "action-copied-equation",
        }
    );
    assert!(
        lock_unpoisoned(&harness.clipboard.texts)
            .iter()
            .any(|text| text == "12 * 12 = 144")
    );
    assert_eq!(
        harness
            .dispatcher
            .dispatch(&ActionRequest {
                revision: Revision(4),
                action: ActionId::RunCommand,
                target: ActionTarget::Item {
                    id: TargetId::for_command(Command::Quit),
                    kind: Kind::Action,
                    title: "Quit".into(),
                    target: Target::Command(Command::Quit),
                },
            })
            .expect("run command"),
        DispatchOutcome::Command(Command::Quit)
    );
}

#[derive(Default)]
struct FakeWin32ClipboardOps {
    events: Vec<&'static str>,
    owner_alive: bool,
    clipboard_open: bool,
    open_owner: Option<usize>,
    clipboard_owner: Option<usize>,
    allocs_live: usize,
    fail_open: bool,
    fail_empty: bool,
    fail_set: bool,
}

impl ClipboardSessionOps for FakeWin32ClipboardOps {
    type Owner = usize;
    type Mem = usize;

    fn create_owner(&mut self) -> Result<usize, u32> {
        self.owner_alive = true;
        self.events.push("create_owner");
        Ok(0x1234)
    }

    fn destroy_owner(&mut self, owner: usize) {
        assert_eq!(owner, 0x1234);
        assert!(
            !self.clipboard_open,
            "CloseClipboard MUST run before DestroyWindow(owner)"
        );
        self.owner_alive = false;
        self.events.push("destroy_owner");
    }

    fn is_valid_owner(&self, owner: usize) -> bool {
        owner != 0
    }

    fn alloc_mem(&mut self, _bytes: &[u8]) -> Result<usize, ClipboardError> {
        self.allocs_live += 1;
        self.events.push("alloc_mem");
        Ok(0x9000)
    }

    fn free_mem(&mut self, _mem: usize) {
        assert!(self.allocs_live > 0, "double free detected");
        self.allocs_live -= 1;
        self.events.push("free_mem");
    }

    fn open_clipboard(&mut self, owner: usize) -> Result<(), u32> {
        assert!(owner != 0, "OpenClipboard MUST pass non-null owner HWND");
        assert!(self.owner_alive, "owner HWND must be alive");
        if self.fail_open {
            return Err(5);
        }
        self.clipboard_open = true;
        self.open_owner = Some(owner);
        self.events.push("open_clipboard");
        Ok(())
    }

    fn close_clipboard(&mut self) {
        assert!(self.clipboard_open);
        assert!(
            self.owner_alive,
            "owner must stay alive through CloseClipboard"
        );
        self.clipboard_open = false;
        self.events.push("close_clipboard");
    }

    fn empty_clipboard(&mut self) -> Result<(), u32> {
        assert!(self.clipboard_open);
        if self.fail_empty {
            return Err(1418);
        }
        self.clipboard_owner = self.open_owner;
        self.events.push("empty_clipboard");
        Ok(())
    }

    fn set_clipboard_data(&mut self, _format: u32, _mem: usize) -> Result<(), u32> {
        assert!(self.clipboard_open);
        assert!(
            self.clipboard_owner.is_some_and(|h| h != 0),
            "SetClipboardData requires non-null clipboard owner set by EmptyClipboard"
        );
        if self.fail_set {
            return Err(1418);
        }
        // Ownership transfers to Windows on success.
        self.allocs_live -= 1;
        self.events.push("set_clipboard_data");
        Ok(())
    }
}

#[test]
fn clipboard_win32_session_requires_non_null_owner_and_cleans_up_in_raii_order() {
    let mut ok_ops = FakeWin32ClipboardOps::default();
    write_clipboard_with_ops(&mut ok_ops, 13, b"a\0\0\0", Duration::ZERO)
        .expect("valid owner session succeeds");
    assert_eq!(
        ok_ops.events,
        vec![
            "create_owner",
            "alloc_mem",
            "open_clipboard",
            "empty_clipboard",
            "set_clipboard_data",
            "close_clipboard",
            "destroy_owner",
        ]
    );
    assert!(!ok_ops.owner_alive && !ok_ops.clipboard_open && ok_ops.allocs_live == 0);

    for (label, fail_open, fail_empty, fail_set) in [
        ("open", true, false, false),
        ("empty", false, true, false),
        ("set", false, false, true),
    ] {
        let mut ops = FakeWin32ClipboardOps {
            fail_open,
            fail_empty,
            fail_set,
            ..FakeWin32ClipboardOps::default()
        };
        let res = write_clipboard_with_ops(&mut ops, 13, b"x\0", Duration::ZERO);
        assert!(res.is_err(), "{label} failure must return Err");
        assert!(
            !ops.owner_alive && !ops.clipboard_open && ops.allocs_live == 0,
            "{label} failure must leave zero leaked handles or allocations"
        );
    }
}

#[test]
fn clipboard_encoders_enforce_16_mib_cap_incrementally() {
    let max_chars = (MAX_CLIPBOARD_BYTES / 2) - 1;
    let exact = "a".repeat(max_chars);
    let encoded = encode_cf_unicodetext(&exact).expect("exact 16 MiB cap must fit");
    assert_eq!(encoded.len(), MAX_CLIPBOARD_BYTES);

    let too_big = "a".repeat(max_chars + 1);
    assert_eq!(
        encode_cf_unicodetext(&too_big),
        Err(ClipboardError::PayloadTooLarge)
    );

    let huge_path = PathBuf::from("x".repeat(MAX_CLIPBOARD_BYTES / 2));
    assert_eq!(
        encode_cf_hdrop(&[huge_path]),
        Err(ClipboardError::PayloadTooLarge)
    );
}
