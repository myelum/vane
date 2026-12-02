//! Settings Workbench controller bridging `vane-ui` commands to atomic `launch.toml`
//! persistence, transactional hotkey rebinding, and live OS accessibility/index updates.
//!
//! Runs strictly on a background worker thread so disk I/O and Win32 hotkey registration
//! never execute on the GPUI UI thread.

use std::path::Path;

use vane_ui::theme::{Appearance, SystemAccessibility};
use vane_ui::workbench::{
    CorruptStoreNotice, HotkeyRebindFeedback, ProviderKind, WorkbenchCommand, WorkbenchIndexStatus,
    WorkbenchProviderToggles, WorkbenchSnapshot,
};

use super::rebind::{
    HotkeyBinding, HotkeyHandle, HotkeyRebinder, HotkeyRegError, HotkeyRegistrar, RebindError,
    RebindOutcome,
};
use super::store::{LaunchSettings, LoadOutcome, ProviderToggles, SettingsStore};
use crate::local::CoverageStatus;

/// Effects produced by applying one [`WorkbenchCommand`] to [`SettingsController`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsEffects {
    /// Updated full Workbench snapshot to sync back to the UI thread.
    pub snapshot: WorkbenchSnapshot,
    /// `true` when theme, backdrop, or reduced-motion changed and the panel should refresh.
    pub appearance_changed: bool,
    /// `true` when the caller should probe/reconnect the background index service.
    pub refresh_index: bool,
}

/// Stateful coordinator owning `launch.toml`, transactional hotkey state, and live UI status.
pub struct SettingsController {
    store: Option<SettingsStore>,
    settings: LaunchSettings,
    rebinder: HotkeyRebinder,
    accessibility: SystemAccessibility,
    index_status: WorkbenchIndexStatus,
    corrupt_store: Option<CorruptStoreNotice>,
    hotkey_feedback: HotkeyRebindFeedback,
    persistence_error: Option<String>,
}

impl SettingsController {
    /// Load `launch.toml` from `store` without overwriting corrupt files, paired with initial OS flags.
    #[must_use]
    pub fn load(store: SettingsStore, accessibility: SystemAccessibility) -> Self {
        let mut persistence_error = None;
        let mut corrupt_store = None;
        let settings = match store.load() {
            Ok(LoadOutcome::Loaded(loaded)) | Ok(LoadOutcome::Defaults(loaded)) => loaded,
            Ok(LoadOutcome::CorruptPreserved {
                backup_path,
                defaults,
                reason,
            }) => {
                corrupt_store = Some(CorruptStoreNotice {
                    backup_name: backup_display_name(&backup_path),
                    reason,
                });
                defaults
            }
            Err(err) => {
                persistence_error = Some(err.to_string());
                LaunchSettings::default()
            }
        };
        let rebinder = HotkeyRebinder::from_active(settings.hotkey, HotkeyHandle(0));
        Self {
            store: Some(store),
            settings,
            rebinder,
            accessibility,
            index_status: WorkbenchIndexStatus::default(),
            corrupt_store,
            hotkey_feedback: HotkeyRebindFeedback::Idle,
            persistence_error,
        }
    }

    /// Construct an in-memory fallback controller when no per-user config directory is available.
    #[must_use]
    pub fn in_memory(settings: LaunchSettings, accessibility: SystemAccessibility) -> Self {
        let rebinder = HotkeyRebinder::from_active(settings.hotkey, HotkeyHandle(0));
        Self {
            store: None,
            settings,
            rebinder,
            accessibility,
            index_status: WorkbenchIndexStatus::default(),
            corrupt_store: None,
            hotkey_feedback: HotkeyRebindFeedback::Idle,
            persistence_error: None,
        }
    }

    /// Seed the transactional rebinder with the live OS hotkey slot registered at startup.
    pub fn attach_active_hotkey(&mut self, binding: HotkeyBinding, handle: HotkeyHandle) {
        self.rebinder = HotkeyRebinder::from_active(binding, handle);
        self.settings.hotkey = binding;
    }

    /// Borrow the current persisted launcher settings.
    #[must_use]
    pub const fn settings(&self) -> &LaunchSettings {
        &self.settings
    }

    /// Build the combined [`Appearance`] from persisted user settings and live OS flags.
    #[must_use]
    pub fn appearance(&self) -> Appearance {
        Appearance {
            choice: self.settings.theme.into(),
            backdrop: self.settings.backdrop.into(),
            user_reduce_motion: self.settings.reduce_motion,
            accessibility: self.accessibility,
        }
    }

    /// Build a complete [`WorkbenchSnapshot`] reflecting current settings, feedback, and status.
    #[must_use]
    pub fn snapshot(&self) -> WorkbenchSnapshot {
        WorkbenchSnapshot {
            appearance: self.appearance(),
            active_hotkey: self.rebinder.active_binding().to_string(),
            hotkey_feedback: self.hotkey_feedback.clone(),
            providers: toggles_to_workbench(self.settings.providers),
            index_status: self.index_status.clone(),
            corrupt_store: self.corrupt_store.clone(),
            persistence_error: self.persistence_error.clone(),
        }
    }

    /// Refresh operating-system accessibility flags without altering persisted user preferences.
    pub fn update_accessibility(
        &mut self,
        accessibility: SystemAccessibility,
    ) -> WorkbenchSnapshot {
        self.accessibility = accessibility;
        self.snapshot()
    }

    /// Translate and store a live [`CoverageStatus`] update from `FileRouter`.
    pub fn update_coverage(&mut self, coverage: &CoverageStatus) -> WorkbenchIndexStatus {
        let mapped = coverage_to_workbench_status(coverage);
        self.index_status = mapped.clone();
        mapped
    }

    /// Apply one [`WorkbenchCommand`], persisting atomically and keeping working hotkeys safe.
    pub fn apply_command<R: HotkeyRegistrar>(
        &mut self,
        command: WorkbenchCommand,
        registrar: &mut R,
    ) -> SettingsEffects {
        let mut appearance_changed = false;
        let mut refresh_index = false;

        match command {
            WorkbenchCommand::SetTheme(choice) => {
                self.settings.theme = choice.into();
                appearance_changed = true;
                self.persist_current();
            }
            WorkbenchCommand::SetBackdrop(backdrop) => {
                self.settings.backdrop = backdrop.into();
                appearance_changed = true;
                self.persist_current();
            }
            WorkbenchCommand::SetReduceMotion(enabled) => {
                self.settings.reduce_motion = enabled;
                appearance_changed = true;
                self.persist_current();
            }
            WorkbenchCommand::RebindHotkey(raw) => {
                self.apply_hotkey_rebind(&raw, registrar);
            }
            WorkbenchCommand::ToggleProvider { provider, enabled } => {
                set_provider_toggle(&mut self.settings.providers, provider, enabled);
                self.persist_current();
            }
            WorkbenchCommand::RefreshIndexStatus => {
                refresh_index = true;
            }
            WorkbenchCommand::RecoverCorruptStore => {
                self.persist_current();
            }
        }

        SettingsEffects {
            snapshot: self.snapshot(),
            appearance_changed,
            refresh_index,
        }
    }

    fn apply_hotkey_rebind<R: HotkeyRegistrar>(&mut self, raw: &str, registrar: &mut R) {
        let kept = self.rebinder.active_binding().to_string();
        let candidate = match raw.parse::<HotkeyBinding>() {
            Ok(binding) => binding,
            Err(err) => {
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: raw.to_owned(),
                    kept,
                    detail: err.to_string(),
                };
                return;
            }
        };

        let result = match &self.store {
            Some(store) => {
                self.rebinder
                    .rebind_and_save(registrar, store, &mut self.settings, candidate)
            }
            None => {
                let outcome = self.rebinder.rebind(registrar, candidate);
                if outcome.is_ok() {
                    self.settings.hotkey = candidate;
                }
                outcome
            }
        };

        match result {
            Ok(RebindOutcome::Rebound { active, .. } | RebindOutcome::Unchanged(active)) => {
                self.corrupt_store = None;
                self.persistence_error = None;
                self.hotkey_feedback = HotkeyRebindFeedback::Saved {
                    active: active.to_string(),
                };
            }
            Err(RebindError::RegisterFailed {
                attempted,
                kept,
                source,
            }) => {
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: attempted.to_string(),
                    kept: kept.to_string(),
                    detail: source.to_string(),
                };
            }
            Err(RebindError::PersistFailed {
                attempted,
                kept,
                source,
            }) => {
                self.persistence_error = Some(source.to_string());
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: attempted.to_string(),
                    kept: kept.to_string(),
                    detail: source.to_string(),
                };
            }
        }
    }

    fn persist_current(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        match store.save(&self.settings) {
            Ok(()) => {
                self.corrupt_store = None;
                self.persistence_error = None;
            }
            Err(err) => {
                self.persistence_error = Some(err.to_string());
            }
        }
    }
}

/// No-op registrar for non-Windows development hosts where OS global hotkeys are absent.
#[derive(Debug, Default)]
pub struct FallbackHotkeyRegistrar {
    next_id: i32,
}

impl HotkeyRegistrar for FallbackHotkeyRegistrar {
    fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
        binding.validate()?;
        self.next_id = self.next_id.saturating_add(1);
        Ok(HotkeyHandle(self.next_id))
    }

    fn unregister(&mut self, _handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
        Ok(())
    }
}

/// Convert persisted `launch.toml` [`ProviderToggles`] into [`WorkbenchProviderToggles`].
#[must_use]
pub const fn toggles_to_workbench(toggles: ProviderToggles) -> WorkbenchProviderToggles {
    WorkbenchProviderToggles {
        index: toggles.index,
        files: toggles.files,
        apps: toggles.apps,
        windows: toggles.windows,
        calculator: toggles.calculator,
        content: toggles.content,
    }
}

/// Map `FileRouter`'s live [`CoverageStatus`] into the Workbench's [`WorkbenchIndexStatus`].
#[must_use]
pub const fn coverage_to_workbench_status(coverage: &CoverageStatus) -> WorkbenchIndexStatus {
    match *coverage {
        CoverageStatus::Online {
            files,
            building,
            unknown_revision,
        } => WorkbenchIndexStatus::Online {
            files,
            building,
            unknown_revision,
        },
        CoverageStatus::BusyTemporary => WorkbenchIndexStatus::BusyTemporary,
        CoverageStatus::LocalFallbackDegraded {
            roots,
            degraded_volumes,
            ..
        } => WorkbenchIndexStatus::Degraded {
            roots,
            degraded_volumes,
        },
        CoverageStatus::LocalFallbackOffline { roots, .. } => {
            WorkbenchIndexStatus::Offline { roots }
        }
        CoverageStatus::LocalFallbackAccountUnavailable { roots, .. } => {
            WorkbenchIndexStatus::AccountUnavailable { roots }
        }
    }
}

fn set_provider_toggle(toggles: &mut ProviderToggles, provider: ProviderKind, enabled: bool) {
    match provider {
        ProviderKind::Index => toggles.index = enabled,
        ProviderKind::Files => toggles.files = enabled,
        ProviderKind::Apps => toggles.apps = enabled,
        ProviderKind::Windows => toggles.windows = enabled,
        ProviderKind::Calculator => toggles.calculator = enabled,
        ProviderKind::Content => toggles.content = enabled,
    }
}

fn backup_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("launch.toml.corrupt")
        .to_owned()
}
