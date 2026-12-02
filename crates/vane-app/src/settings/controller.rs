//! Settings Workbench controller bridging `vane-ui` commands to atomic `launch.toml`
//! persistence, transactional hotkey rebinding, and live OS accessibility/index updates.
//!
//! Runs strictly on a background worker thread so disk I/O and Win32 hotkey registration
//! never execute on the GPUI UI thread.

use std::path::Path;

use vane_ui::l10n;
use vane_ui::theme::{Appearance, BackdropPreference, SystemAccessibility, ThemeChoice};
use vane_ui::workbench::{
    CorruptStoreNotice, HotkeyRebindFeedback, ProviderKind, WorkbenchCommand, WorkbenchIndexStatus,
    WorkbenchProviderToggles, WorkbenchSnapshot,
};

use super::rebind::{
    HotkeyBinding, HotkeyHandle, HotkeyParseError, HotkeyRebinder, HotkeyRegError, HotkeyRegistrar,
    RebindError, RebindOutcome,
};
use super::store::{LaunchSettings, LoadOutcome, ProviderToggles, SettingsError, SettingsStore};
use crate::local::CoverageStatus;

/// Effects produced by applying one [`WorkbenchCommand`] to [`SettingsController`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsEffects {
    /// Updated full Workbench snapshot to sync back to the UI thread.
    pub snapshot: WorkbenchSnapshot,
    /// `true` when theme, backdrop, or reduced-motion changed and the panel should refresh.
    pub appearance_changed: bool,
    /// `true` when any search provider toggle changed and the live search coordinator must update.
    pub providers_changed: bool,
    /// `true` when the caller should probe the background index service and release the pipe.
    pub refresh_index: bool,
}

enum StoreState {
    Ready(SettingsStore),
    LockedAfterLoadFailure,
    InMemory,
}

/// Stateful coordinator owning `launch.toml`, transactional hotkey state, and live UI status.
pub struct SettingsController {
    store: StoreState,
    settings: LaunchSettings,
    rebinder: HotkeyRebinder,
    accessibility: SystemAccessibility,
    index_status: WorkbenchIndexStatus,
    corrupt_store: Option<CorruptStoreNotice>,
    hotkey_feedback: HotkeyRebindFeedback,
    persistence_error: Option<String>,
}

impl SettingsController {
    /// Load `launch.toml` from `store` without overwriting corrupt or unreadable files.
    ///
    /// If reading or renaming aside a corrupt file fails, persistence is locked read-only
    /// so later preference edits can never overwrite the unread original without a backup.
    #[must_use]
    pub fn load(store: SettingsStore, accessibility: SystemAccessibility) -> Self {
        let mut persistence_error = None;
        let mut corrupt_store = None;
        let (store_state, settings) = match store.load() {
            Ok(LoadOutcome::Loaded(loaded)) | Ok(LoadOutcome::Defaults(loaded)) => {
                (StoreState::Ready(store), loaded)
            }
            Ok(LoadOutcome::CorruptPreserved {
                backup_path,
                defaults,
                reason,
            }) => {
                corrupt_store = Some(CorruptStoreNotice {
                    backup_name: backup_display_name(&backup_path),
                    reason,
                });
                (StoreState::Ready(store), defaults)
            }
            Err(_err) => {
                persistence_error = Some(l10n::text("settings-err-save-locked"));
                (
                    StoreState::LockedAfterLoadFailure,
                    LaunchSettings::default(),
                )
            }
        };
        let rebinder = HotkeyRebinder::unregistered(settings.hotkey);
        Self {
            store: store_state,
            settings,
            rebinder,
            accessibility,
            index_status: WorkbenchIndexStatus::Checking,
            corrupt_store,
            hotkey_feedback: HotkeyRebindFeedback::Idle,
            persistence_error,
        }
    }

    /// Construct an in-memory fallback controller when no per-user config directory is available.
    #[must_use]
    pub fn in_memory(settings: LaunchSettings, accessibility: SystemAccessibility) -> Self {
        let rebinder = HotkeyRebinder::unregistered(settings.hotkey);
        Self {
            store: StoreState::InMemory,
            settings,
            rebinder,
            accessibility,
            index_status: WorkbenchIndexStatus::Checking,
            corrupt_store: None,
            hotkey_feedback: HotkeyRebindFeedback::Idle,
            persistence_error: None,
        }
    }

    /// Seed the transactional rebinder with the live OS hotkey slot confirmed at startup.
    pub fn attach_active_hotkey(&mut self, binding: HotkeyBinding, handle: HotkeyHandle) {
        self.rebinder = HotkeyRebinder::from_active(binding, handle);
        self.settings.hotkey = binding;
    }

    /// `true` when saving is disabled because startup could not read or preserve `launch.toml`.
    #[must_use]
    pub const fn is_persistence_locked(&self) -> bool {
        matches!(self.store, StoreState::LockedAfterLoadFailure)
    }

    /// Borrow the current launcher settings.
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
            active_hotkey: self
                .rebinder
                .registered_binding()
                .map(|binding| binding.to_string()),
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

    /// Cycle between System, Light, and Dark themes and persist safely.
    pub fn cycle_theme<R: HotkeyRegistrar>(&mut self, registrar: &mut R) -> SettingsEffects {
        let next = ThemeChoice::from(self.settings.theme).next();
        self.apply_command(WorkbenchCommand::SetTheme(next), registrar)
    }

    /// Toggle translucent glass backdrop between Acrylic and Matte Opaque and persist safely.
    pub fn toggle_glass<R: HotkeyRegistrar>(&mut self, registrar: &mut R) -> SettingsEffects {
        let current = BackdropPreference::from(self.settings.backdrop);
        let next = if current == BackdropPreference::Opaque {
            BackdropPreference::Acrylic
        } else {
            BackdropPreference::Opaque
        };
        self.apply_command(WorkbenchCommand::SetBackdrop(next), registrar)
    }

    /// Toggle user reduced-motion preference and persist safely.
    pub fn toggle_reduce_motion<R: HotkeyRegistrar>(
        &mut self,
        registrar: &mut R,
    ) -> SettingsEffects {
        let next = !self.settings.reduce_motion;
        self.apply_command(WorkbenchCommand::SetReduceMotion(next), registrar)
    }

    /// Apply one [`WorkbenchCommand`], persisting atomically and keeping working hotkeys safe.
    pub fn apply_command<R: HotkeyRegistrar>(
        &mut self,
        command: WorkbenchCommand,
        registrar: &mut R,
    ) -> SettingsEffects {
        let mut appearance_changed = false;
        let mut providers_changed = false;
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
                providers_changed = true;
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
            providers_changed,
            refresh_index,
        }
    }

    fn apply_hotkey_rebind<R: HotkeyRegistrar>(&mut self, raw: &str, registrar: &mut R) {
        let kept = self
            .rebinder
            .registered_binding()
            .map(|binding| binding.to_string());
        let candidate = match raw.parse::<HotkeyBinding>() {
            Ok(binding) => binding,
            Err(err) => {
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: raw.to_owned(),
                    kept,
                    detail: localize_parse_error(&err),
                };
                return;
            }
        };

        let (result, persisted_on_change) = match &self.store {
            StoreState::Ready(store) => (
                self.rebinder
                    .rebind_and_save(registrar, store, &mut self.settings, candidate),
                true,
            ),
            StoreState::LockedAfterLoadFailure => {
                let detail = l10n::text("settings-err-save-locked");
                self.persistence_error = Some(detail.clone());
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: candidate.to_string(),
                    kept,
                    detail,
                };
                return;
            }
            StoreState::InMemory => {
                let outcome = self.rebinder.rebind(registrar, candidate);
                if outcome.is_ok() {
                    self.settings.hotkey = candidate;
                }
                (outcome, false)
            }
        };

        self.apply_rebind_result(result, persisted_on_change);
    }

    fn apply_rebind_result(
        &mut self,
        result: Result<RebindOutcome, RebindError>,
        persisted_on_change: bool,
    ) {
        match result {
            Ok(RebindOutcome::Rebound { active, .. } | RebindOutcome::Registered(active)) => {
                if persisted_on_change {
                    self.corrupt_store = None;
                    self.persistence_error = None;
                }
                self.hotkey_feedback = HotkeyRebindFeedback::Saved {
                    active: active.to_string(),
                };
            }
            Ok(RebindOutcome::Unchanged(active)) => {
                // Unchanged is a no-op that did not save to disk: preserve any corrupt/error banners.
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
                    kept: kept.map(|binding| binding.to_string()),
                    detail: localize_reg_error(source),
                };
            }
            Err(RebindError::PersistFailed {
                attempted,
                kept,
                source,
            }) => {
                let detail = localize_settings_error(&source);
                self.persistence_error = Some(detail.clone());
                self.hotkey_feedback = HotkeyRebindFeedback::Failed {
                    attempted: attempted.to_string(),
                    kept: kept.map(|binding| binding.to_string()),
                    detail,
                };
            }
        }
    }

    fn persist_current(&mut self) {
        match &self.store {
            StoreState::InMemory => {}
            StoreState::LockedAfterLoadFailure => {
                self.persistence_error = Some(l10n::text("settings-err-save-locked"));
            }
            StoreState::Ready(store) => match store.save(&self.settings) {
                Ok(()) => {
                    self.corrupt_store = None;
                    self.persistence_error = None;
                }
                Err(err) => {
                    self.persistence_error = Some(localize_settings_error(&err));
                }
            },
        }
    }
}

/// Map [`HotkeyParseError`] into localized Fluent copy without exposing raw English error strings.
#[must_use]
pub fn localize_parse_error(error: &HotkeyParseError) -> String {
    match error {
        HotkeyParseError::Empty => l10n::text("hotkey-err-empty"),
        HotkeyParseError::MissingModifier => l10n::text("hotkey-err-missing-modifier"),
        HotkeyParseError::MissingKey => l10n::text("hotkey-err-missing-key"),
        HotkeyParseError::DuplicateModifier(token) => {
            l10n::format("hotkey-err-duplicate-modifier", &[("token", token)])
        }
        HotkeyParseError::MultipleKeys => l10n::text("hotkey-err-multiple-keys"),
        HotkeyParseError::UnknownToken(token) => {
            l10n::format("hotkey-err-unknown-token", &[("token", token)])
        }
    }
}

/// Map [`HotkeyRegError`] into localized Fluent copy without exposing raw English error strings.
#[must_use]
pub fn localize_reg_error(error: HotkeyRegError) -> String {
    match error {
        HotkeyRegError::AlreadyRegistered => l10n::text("hotkey-err-already-registered"),
        HotkeyRegError::InvalidBinding => l10n::text("hotkey-err-invalid-binding"),
        HotkeyRegError::ListenerUnavailable => l10n::text("hotkey-err-listener-unavailable"),
        HotkeyRegError::OsError(code) => {
            l10n::format("hotkey-err-os", &[("code", &code.to_string())])
        }
    }
}

/// Map [`SettingsError`] into localized Fluent copy without exposing raw English error strings.
#[must_use]
pub fn localize_settings_error(error: &SettingsError) -> String {
    match error {
        SettingsError::UnsupportedSchema(version) => l10n::format(
            "settings-err-unsupported-schema",
            &[("version", &version.to_string())],
        ),
        SettingsError::InvalidSettings(_) => l10n::text("settings-err-invalid"),
        SettingsError::MissingParentDir(_) => l10n::text("settings-err-missing-parent"),
        SettingsError::Serialize(_) => l10n::text("settings-err-serialize"),
        SettingsError::ReplacePreservedBoth { .. } => {
            l10n::text("settings-err-replace-preserved-both")
        }
        SettingsError::ReplaceFailed { code, .. } => l10n::format(
            "settings-err-replace-failed",
            &[("code", &code.to_string())],
        ),
        SettingsError::Io(_) => l10n::text("settings-err-io"),
    }
}

/// No-op registrar strictly for non-Windows development hosts where Win32 global hotkeys are absent.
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
