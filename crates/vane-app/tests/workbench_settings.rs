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
    assert_eq!(failed.snapshot.active_hotkey, "Alt+Space");
    assert!(
        matches!(
            failed.snapshot.hotkey_feedback,
            HotkeyRebindFeedback::Failed {
                ref attempted,
                ref kept,
                ..
            } if attempted == "Ctrl+Alt+Space" && kept == "Alt+Space"
        ),
        "expected Failed feedback retaining Alt+Space, got {:?}",
        failed.snapshot.hotkey_feedback
    );
    assert!(
        reg.unregistered.is_empty(),
        "failed rebind must never unregister the previous working slot"
    );

    // Invalid syntax also fails visibly and keeps Alt+Space active.
    let invalid = ctrl.apply_command(WorkbenchCommand::RebindHotkey("Space".to_owned()), &mut reg);
    assert_eq!(invalid.snapshot.active_hotkey, "Alt+Space");
    assert!(matches!(
        invalid.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Failed { .. }
    ));

    // Clean rebind to Ctrl+Shift+Space registers new first, persists, and retires handle 1.
    let ok = ctrl.apply_command(
        WorkbenchCommand::RebindHotkey("Ctrl+Shift+Space".to_owned()),
        &mut reg,
    );
    assert_eq!(ok.snapshot.active_hotkey, "Ctrl+Shift+Space");
    assert_eq!(
        ok.snapshot.hotkey_feedback,
        HotkeyRebindFeedback::Saved {
            active: "Ctrl+Shift+Space".to_owned()
        }
    );
    assert_eq!(reg.unregistered, vec![HotkeyHandle(1)]);

    let reloaded = SettingsController::load(store, SystemAccessibility::default());
    assert_eq!(reloaded.snapshot().active_hotkey, "Ctrl+Shift+Space");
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
