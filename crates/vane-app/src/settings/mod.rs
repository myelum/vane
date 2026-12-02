//! Atomic versioned settings storage (`launch.toml`) and transactional hotkey rebinding.
//!
//! Preserves corrupt settings files untouched on load, saves updates crash-atomically
//! via same-folder flush+replace, and registers new hotkeys before retiring old ones.

pub mod controller;
pub mod rebind;
pub mod store;

pub use controller::{
    FallbackHotkeyRegistrar, SettingsController, SettingsEffects, coverage_to_workbench_status,
    localize_parse_error, localize_reg_error, localize_settings_error, toggles_to_workbench,
};

pub use rebind::{
    HotkeyBinding, HotkeyHandle, HotkeyKey, HotkeyModifiers, HotkeyParseError, HotkeyRebinder,
    HotkeyRegError, HotkeyRegistrar, RebindError, RebindOutcome, UnavailableHotkeyRegistrar,
};
pub use store::{
    AtomicCommitter, BackdropSetting, LaunchSettings, LoadOutcome, MAX_CONFIGURED_ROOTS,
    MAX_SETTINGS_BYTES, PlatformCommitter, ProviderToggles, SETTINGS_SCHEMA_VERSION, SettingsError,
    SettingsStore, ThemeSetting, WindowsReplaceAction, classify_replace_error,
};
