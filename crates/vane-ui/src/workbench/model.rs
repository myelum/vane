//! Pure state models, typed commands, and live update payloads for the Settings Workbench.
//!
//! Keeps Workbench state transitions and accessibility override helpers decoupled from GPUI
//! layout code so `vane-app` can synchronize `launch.toml`, transactional hotkey rebinds,
//! and index coverage status cleanly off the UI thread.

use std::sync::Arc;

use gpui_kit::assets::IconName;

use crate::theme::{Appearance, BackdropPreference, SystemAccessibility, ThemeChoice};

/// Quick global shortcut presets offered in the Hotkey settings card.
pub const HOTKEY_PRESETS: [&str; 3] = ["Alt+Space", "Ctrl+Alt+Space", "Ctrl+Shift+Space"];

/// Implemented Settings sections shown in the Workbench rail.
///
/// Unimplemented Wave 2/3 power tools and v0.2 roots-editing UI are intentionally absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkbenchSection {
    /// Show all implemented Settings cards in one scrollable canvas.
    #[default]
    All,
    /// Theme polarity, backdrop material, and reduced motion.
    Appearance,
    /// Global summon shortcut binding and transactional rebind feedback.
    Hotkey,
    /// Search provider enable/disable toggles persisted in `launch.toml`.
    Providers,
    /// Live index service connection status and local fallback coverage.
    Index,
}

impl WorkbenchSection {
    /// Ordered list of implemented rail entries.
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Appearance,
        Self::Hotkey,
        Self::Providers,
        Self::Index,
    ];

    /// Stable element ID for this rail button.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "workbench-rail-all",
            Self::Appearance => "workbench-rail-appearance",
            Self::Hotkey => "workbench-rail-hotkey",
            Self::Providers => "workbench-rail-providers",
            Self::Index => "workbench-rail-index",
        }
    }

    /// Fluent `.ftl` key for this rail entry's visible label.
    #[must_use]
    pub const fn l10n_key(self) -> &'static str {
        match self {
            Self::All => "workbench-rail-all",
            Self::Appearance => "workbench-rail-appearance",
            Self::Hotkey => "workbench-rail-hotkey",
            Self::Providers => "workbench-rail-providers",
            Self::Index => "workbench-rail-index",
        }
    }

    /// Bundled `gpui-kit-assets` icon for this rail entry.
    #[must_use]
    pub const fn icon(self) -> IconName {
        match self {
            Self::All => IconName::Settings,
            Self::Appearance => IconName::Palette,
            Self::Hotkey => IconName::Settings2,
            Self::Providers => IconName::LayoutDashboard,
            Self::Index => IconName::HardDrive,
        }
    }

    /// `true` when `card` belongs to this active section filter.
    #[must_use]
    pub const fn shows(self, card: Self) -> bool {
        matches!(self, Self::All)
            || matches!(
                (self, card),
                (Self::Appearance, Self::Appearance)
                    | (Self::Hotkey, Self::Hotkey)
                    | (Self::Providers, Self::Providers)
                    | (Self::Index, Self::Index)
            )
    }
}

/// Individual search provider toggleable in the Workbench Providers card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// Background `navo-index` file index service.
    Index,
    /// Local filesystem roots fallback walker.
    Files,
    /// Installed Start Menu / UWP applications.
    Apps,
    /// Open top-level desktop windows.
    Windows,
    /// Inline calculator and unit conversions.
    Calculator,
    /// In-process `rg:` text content search.
    Content,
}

impl ProviderKind {
    /// Display order inside the Providers card.
    pub const ALL: [Self; 6] = [
        Self::Index,
        Self::Files,
        Self::Apps,
        Self::Windows,
        Self::Calculator,
        Self::Content,
    ];

    /// Stable element ID for this provider toggle control.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Index => "provider-toggle-index",
            Self::Files => "provider-toggle-files",
            Self::Apps => "provider-toggle-apps",
            Self::Windows => "provider-toggle-windows",
            Self::Calculator => "provider-toggle-calculator",
            Self::Content => "provider-toggle-content",
        }
    }

    /// Fluent `.ftl` key for this provider's visible name.
    #[must_use]
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Index => "workbench-provider-index",
            Self::Files => "workbench-provider-files",
            Self::Apps => "workbench-provider-apps",
            Self::Windows => "workbench-provider-windows",
            Self::Calculator => "workbench-provider-calculator",
            Self::Content => "workbench-provider-content",
        }
    }

    /// Fluent `.ftl` key for this provider's concise description.
    #[must_use]
    pub const fn hint_key(self) -> &'static str {
        match self {
            Self::Index => "workbench-provider-index-hint",
            Self::Files => "workbench-provider-files-hint",
            Self::Apps => "workbench-provider-apps-hint",
            Self::Windows => "workbench-provider-windows-hint",
            Self::Calculator => "workbench-provider-calculator-hint",
            Self::Content => "workbench-provider-content-hint",
        }
    }
}

/// Per-provider enable/disable state mirrored from `launch.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkbenchProviderToggles {
    /// Query the read-only local index service when available.
    pub index: bool,
    /// Search approved local filesystem roots when needed.
    pub files: bool,
    /// Include installed Start Menu / UWP applications.
    pub apps: bool,
    /// Include open top-level desktop windows.
    pub windows: bool,
    /// Evaluate inline math and unit-conversion expressions.
    pub calculator: bool,
    /// Support in-process `rg:` text content search within approved roots.
    pub content: bool,
}

impl Default for WorkbenchProviderToggles {
    fn default() -> Self {
        Self {
            index: true,
            files: true,
            apps: true,
            windows: true,
            calculator: true,
            content: true,
        }
    }
}

impl WorkbenchProviderToggles {
    /// Read whether `provider` is currently enabled.
    #[must_use]
    pub const fn is_enabled(self, provider: ProviderKind) -> bool {
        match provider {
            ProviderKind::Index => self.index,
            ProviderKind::Files => self.files,
            ProviderKind::Apps => self.apps,
            ProviderKind::Windows => self.windows,
            ProviderKind::Calculator => self.calculator,
            ProviderKind::Content => self.content,
        }
    }

    /// Update the enabled flag for `provider`.
    pub const fn set(&mut self, provider: ProviderKind, enabled: bool) {
        match provider {
            ProviderKind::Index => self.index = enabled,
            ProviderKind::Files => self.files = enabled,
            ProviderKind::Apps => self.apps = enabled,
            ProviderKind::Windows => self.windows = enabled,
            ProviderKind::Calculator => self.calculator = enabled,
            ProviderKind::Content => self.content = enabled,
        }
    }
}

/// Live index connection and local fallback state rendered in the Index status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkbenchIndexStatus {
    /// Connected to the background index service.
    Online {
        /// Indexed file count across healthy volumes.
        files: u64,
        /// Optional lowest active build percentage (`0..=100`).
        building: Option<u8>,
        /// `true` when the service advertises a newer protocol revision than known.
        unknown_revision: bool,
    },
    /// Shared service pipe instances are temporarily busy (`PIPE_BUSY`).
    BusyTemporary,
    /// Service reported blocking volume errors; falling back to local coverage.
    Degraded {
        /// Reachable local fallback roots.
        roots: usize,
        /// Number of volumes reporting blocking errors.
        degraded_volumes: usize,
    },
    /// Index service is stopped or unreachable; serving local fallback coverage.
    Offline {
        /// Reachable local fallback roots.
        roots: usize,
    },
    /// Pipe DACL denied access (`ACCESS_DENIED`) for this Windows account.
    AccountUnavailable {
        /// Reachable local fallback roots.
        roots: usize,
    },
}

impl Default for WorkbenchIndexStatus {
    fn default() -> Self {
        Self::Offline { roots: 0 }
    }
}

/// Visible notice surfaced when `launch.toml` was corrupt on load and renamed aside untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorruptStoreNotice {
    /// Preserved backup file name (or display label) kept untouched on disk.
    pub backup_name: String,
    /// Diagnostic reason the previous file could not be loaded.
    pub reason: String,
}

/// Visible inline status for the most recent transactional hotkey rebind attempt.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HotkeyRebindFeedback {
    /// No rebind feedback currently displayed.
    #[default]
    Idle,
    /// Replacement shortcut registered and persisted cleanly.
    Saved {
        /// Newly active global shortcut chord.
        active: String,
    },
    /// Rebind failed (conflict, invalid syntax, OS error, or save failure); previous binding kept.
    Failed {
        /// Candidate shortcut that failed.
        attempted: String,
        /// Working shortcut that remained active.
        kept: String,
        /// Underlying failure explanation.
        detail: String,
    },
}

/// Complete Workbench state snapshot synchronized between `vane-app` and `vane-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbenchSnapshot {
    /// Active theme polarity, backdrop, reduced motion, and OS accessibility flags.
    pub appearance: Appearance,
    /// Currently active working global summon shortcut chord.
    pub active_hotkey: String,
    /// Inline status for the latest hotkey rebind attempt.
    pub hotkey_feedback: HotkeyRebindFeedback,
    /// Per-provider search toggles persisted in `launch.toml`.
    pub providers: WorkbenchProviderToggles,
    /// Live index service connection and fallback coverage status.
    pub index_status: WorkbenchIndexStatus,
    /// Present when startup preserved a corrupt `launch.toml` aside and awaits user recovery.
    pub corrupt_store: Option<CorruptStoreNotice>,
    /// Visible error message if an atomic settings save failed.
    pub persistence_error: Option<String>,
}

impl Default for WorkbenchSnapshot {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            active_hotkey: crate::summon::PREFERRED_HOTKEY_LABEL.to_owned(),
            hotkey_feedback: HotkeyRebindFeedback::Idle,
            providers: WorkbenchProviderToggles::default(),
            index_status: WorkbenchIndexStatus::default(),
            corrupt_store: None,
            persistence_error: None,
        }
    }
}

/// Typed user command emitted from the Workbench UI to `vane-app`'s settings controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkbenchCommand {
    /// Persist and apply a new theme polarity preference.
    SetTheme(ThemeChoice),
    /// Persist and apply a new window backdrop preference.
    SetBackdrop(BackdropPreference),
    /// Persist and apply user reduced-motion preference.
    SetReduceMotion(bool),
    /// Transactionally rebind the global summon shortcut to `chord`.
    RebindHotkey(String),
    /// Persist an updated enable/disable toggle for `provider`.
    ToggleProvider {
        /// Provider whose state changed.
        provider: ProviderKind,
        /// Desired enabled flag.
        enabled: bool,
    },
    /// Probe or reconnect the background index service.
    RefreshIndexStatus,
    /// Explicitly write clean defaults to `launch.toml` and clear the corrupt-store banner.
    RecoverCorruptStore,
}

/// Live state updates pushed from `vane-app` back into an open [`super::Workbench`] view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkbenchUpdate {
    /// Replace the full Workbench state snapshot.
    SyncSnapshot(WorkbenchSnapshot),
    /// Update user appearance and OS accessibility flags.
    Appearance(Appearance),
    /// Update only operating-system accessibility overrides.
    Accessibility(SystemAccessibility),
    /// Apply the outcome of a transactional hotkey rebind attempt.
    HotkeyResult {
        /// Working shortcut currently active (unchanged on failure).
        active: String,
        /// Inline status feedback describing success or failure.
        feedback: HotkeyRebindFeedback,
    },
    /// Refresh provider toggles.
    Providers(WorkbenchProviderToggles),
    /// Refresh live index service status.
    IndexStatus(WorkbenchIndexStatus),
    /// Clear the corrupt settings banner after recovery succeeds.
    CorruptStoreCleared,
    /// Set or clear an inline persistence error message.
    PersistenceError(Option<String>),
}

/// Callback invoked whenever the user triggers a [`WorkbenchCommand`].
pub type WorkbenchCommandCallback = Arc<dyn Fn(WorkbenchCommand) + Send + Sync>;

/// Return the Fluent key explaining why Matte opaque fallback overrides native glass, if active.
#[must_use]
pub const fn backdrop_override_reason_key(
    accessibility: SystemAccessibility,
) -> Option<&'static str> {
    if accessibility.high_contrast {
        Some("workbench-backdrop-forced-high-contrast")
    } else if accessibility.reduced_transparency {
        Some("workbench-backdrop-forced-transparency")
    } else if !accessibility.backdrop_supported {
        Some("workbench-backdrop-forced-unsupported")
    } else {
        None
    }
}
