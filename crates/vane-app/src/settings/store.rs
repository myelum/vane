//! Versioned atomic settings store (`launch.toml`) with corrupt-file preservation.
//!
//! Saves settings to a unique temp file in the same folder, flushes and syncs to disk,
//! then replaces the live file using crash-atomic OS primitives (`ReplaceFileW` handling
//! `1175`–`1177` with `MoveFileExW` write-through fallback on Windows; rename + parent
//! directory `fsync` on Unix). Corrupt or unsupported files are renamed aside untouched
//! and never overwritten until the user explicitly saves.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vane_ui::theme::{BackdropPreference, ThemeChoice};

use super::rebind::HotkeyBinding;

/// Current supported `launch.toml` schema version.
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// Hard size cap when reading `launch.toml` to prevent unbounded memory allocation.
pub const MAX_SETTINGS_BYTES: usize = 64 * 1024;

/// Maximum number of configured local search roots permitted in `launch.toml`.
pub const MAX_CONFIGURED_ROOTS: usize = 64;

const WIN_ERROR_INVALID_FUNCTION: u32 = 1;
const WIN_ERROR_FILE_NOT_FOUND: u32 = 2;
const WIN_ERROR_NOT_SUPPORTED: u32 = 50;
const WIN_ERROR_UNABLE_TO_REMOVE_REPLACED: u32 = 1175;
const WIN_ERROR_UNABLE_TO_MOVE_REPLACEMENT: u32 = 1176;
const WIN_ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: u32 = 1177;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Persisted theme preference stored in `launch.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeSetting {
    /// Follow the operating system light/dark polarity.
    #[default]
    System,
    /// Always use Deep Water Light.
    Light,
    /// Always use Deep Water Dark.
    Dark,
}

impl From<ThemeSetting> for ThemeChoice {
    fn from(value: ThemeSetting) -> Self {
        match value {
            ThemeSetting::System => Self::System,
            ThemeSetting::Light => Self::Light,
            ThemeSetting::Dark => Self::Dark,
        }
    }
}

impl From<ThemeChoice> for ThemeSetting {
    fn from(value: ThemeChoice) -> Self {
        match value {
            ThemeChoice::System => Self::System,
            ThemeChoice::Light => Self::Light,
            ThemeChoice::Dark => Self::Dark,
        }
    }
}

/// Persisted window backdrop preference stored in `launch.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackdropSetting {
    /// Solid opaque matte surface tokens.
    Opaque,
    /// DWM Acrylic blurred translucent backdrop.
    #[default]
    Acrylic,
    /// Windows 11 Mica desktop-tinted backdrop.
    Mica,
    /// Windows 11 Mica Alt backdrop.
    MicaAlt,
}

impl From<BackdropSetting> for BackdropPreference {
    fn from(value: BackdropSetting) -> Self {
        match value {
            BackdropSetting::Opaque => Self::Opaque,
            BackdropSetting::Acrylic => Self::Acrylic,
            BackdropSetting::Mica => Self::Mica,
            BackdropSetting::MicaAlt => Self::MicaAlt,
        }
    }
}

impl From<BackdropPreference> for BackdropSetting {
    fn from(value: BackdropPreference) -> Self {
        match value {
            BackdropPreference::Opaque => Self::Opaque,
            BackdropPreference::Acrylic => Self::Acrylic,
            BackdropPreference::Mica => Self::Mica,
            BackdropPreference::MicaAlt => Self::MicaAlt,
        }
    }
}

const fn default_true() -> bool {
    true
}

/// Per-provider enable/disable toggles persisted in `launch.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderToggles {
    /// Query the read-only local index service when available.
    #[serde(default = "default_true")]
    pub index: bool,
    /// Search approved local filesystem roots when needed.
    #[serde(default = "default_true")]
    pub files: bool,
    /// Include installed Start Menu / UWP applications.
    #[serde(default = "default_true")]
    pub apps: bool,
    /// Include open top-level desktop windows.
    #[serde(default = "default_true")]
    pub windows: bool,
    /// Evaluate inline math and unit-conversion expressions.
    #[serde(default = "default_true")]
    pub calculator: bool,
    /// Support in-process `rg:` text content search within approved roots.
    #[serde(default = "default_true")]
    pub content: bool,
}

impl Default for ProviderToggles {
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

/// Versioned Vane launcher configuration persisted in `launch.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchSettings {
    /// On-disk schema version (`1`).
    pub schema_version: u32,
    /// Preferred light, dark, or system theme polarity.
    #[serde(default)]
    pub theme: ThemeSetting,
    /// Preferred native backdrop material.
    #[serde(default)]
    pub backdrop: BackdropSetting,
    /// User opt-in to reduced motion (OS accessibility overrides still apply).
    #[serde(default)]
    pub reduce_motion: bool,
    /// Global summon shortcut binding.
    #[serde(default)]
    pub hotkey: HotkeyBinding,
    /// Per-provider search toggles.
    #[serde(default)]
    pub providers: ProviderToggles,
    /// Approved local search root directories.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
}

impl Default for LaunchSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            theme: ThemeSetting::System,
            backdrop: BackdropSetting::Acrylic,
            reduce_motion: false,
            hotkey: HotkeyBinding::default(),
            providers: ProviderToggles::default(),
            roots: Vec::new(),
        }
    }
}

impl LaunchSettings {
    /// Validate semantic invariants before accepting loaded or to-be-saved settings.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.schema_version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsError::UnsupportedSchema(self.schema_version));
        }
        self.hotkey
            .validate()
            .map_err(|err| SettingsError::InvalidSettings(err.to_string()))?;
        if self.roots.len() > MAX_CONFIGURED_ROOTS {
            return Err(SettingsError::InvalidSettings(format!(
                "configured roots ({}) exceed cap ({MAX_CONFIGURED_ROOTS})",
                self.roots.len()
            )));
        }
        for root in &self.roots {
            let os = root.as_os_str();
            if os.is_empty() || os.to_string_lossy().contains('\0') {
                return Err(SettingsError::InvalidSettings(
                    "configured root path must be non-empty and contain no NUL bytes".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Non-fatal outcome returned by [`SettingsStore::load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Valid `launch.toml` loaded and validated from disk.
    Loaded(LaunchSettings),
    /// No `launch.toml` existed on disk yet; returned defaults without writing a file.
    Defaults(LaunchSettings),
    /// Existing `launch.toml` was corrupt or unsupported; renamed aside untouched.
    CorruptPreserved {
        /// Preserved backup path containing the exact original corrupt file bytes.
        backup_path: PathBuf,
        /// Safe in-memory defaults (not written to disk until the user explicitly saves).
        defaults: LaunchSettings,
        /// Diagnostic summary of why the file could not be loaded.
        reason: String,
    },
}

/// Errors produced while validating, serializing, or atomically saving `launch.toml`.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// Unsupported `schema_version` field value.
    #[error("unsupported settings schema version {0}")]
    UnsupportedSchema(u32),
    /// Settings failed semantic validation before save.
    #[error("invalid settings: {0}")]
    InvalidSettings(String),
    /// Settings path lacked a valid parent directory for same-folder atomic temp files.
    #[error("settings path `{0}` has no parent directory")]
    MissingParentDir(PathBuf),
    /// TOML serialization error.
    #[error("could not serialize launch.toml: {0}")]
    Serialize(#[from] toml::ser::Error),
    /// Windows `ReplaceFileW` failed with error `1177`; both original and temp files were preserved.
    #[error("atomic replace left both `{target}` and `{replacement}` intact (Win32 error 1177)")]
    ReplacePreservedBoth {
        /// Original settings target path.
        target: PathBuf,
        /// Flushed replacement file kept on disk for manual recovery.
        replacement: PathBuf,
    },
    /// Atomic replace failed with a specific platform error code while preserving the target.
    #[error("atomic replace failed (code {code}): {source}")]
    ReplaceFailed {
        /// Platform error code (such as Win32 `1175` or `1176`).
        code: u32,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
    /// Underlying filesystem I/O failure.
    #[error("settings store I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Decision table for Windows `ReplaceFileW` error codes (`1175`–`1177` and fallbacks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsReplaceAction {
    /// Target missing or filesystem lacks `ReplaceFileW`; fall back to `MoveFileExW` write-through.
    FallbackMoveFileEx,
    /// Error `1177`: preserve BOTH target and replacement files untouched and report error.
    KeepBothFiles,
    /// Error `1175`, `1176`, or other error: abort replace without overwriting target.
    AbortKeepTarget(u32),
}

/// Classify a Win32 error code returned by `ReplaceFileW`.
#[must_use]
pub const fn classify_replace_error(code: u32) -> WindowsReplaceAction {
    match code {
        WIN_ERROR_FILE_NOT_FOUND | WIN_ERROR_INVALID_FUNCTION | WIN_ERROR_NOT_SUPPORTED => {
            WindowsReplaceAction::FallbackMoveFileEx
        }
        WIN_ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 => WindowsReplaceAction::KeepBothFiles,
        WIN_ERROR_UNABLE_TO_REMOVE_REPLACED | WIN_ERROR_UNABLE_TO_MOVE_REPLACEMENT => {
            WindowsReplaceAction::AbortKeepTarget(code)
        }
        other => WindowsReplaceAction::AbortKeepTarget(other),
    }
}

/// Strategy committing a flushed same-folder temp file onto the live `launch.toml` path.
pub trait AtomicCommitter: Send + Sync {
    /// Atomically replace `target_path` with `temp_path`.
    ///
    /// On [`SettingsError::ReplacePreservedBoth`], the caller MUST NOT delete `temp_path`.
    fn commit_temp(&self, temp_path: &Path, target_path: &Path) -> Result<(), SettingsError>;
}

/// Default production crash-atomic file replacer for Windows and Unix.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformCommitter;

impl AtomicCommitter for PlatformCommitter {
    fn commit_temp(&self, temp_path: &Path, target_path: &Path) -> Result<(), SettingsError> {
        #[cfg(windows)]
        {
            replace_file_windows(temp_path, target_path)
        }
        #[cfg(not(windows))]
        {
            fs::rename(temp_path, target_path)?;
            if let Some(parent) = target_path.parent() {
                sync_dir(parent)?;
            }
            Ok(())
        }
    }
}

/// Crash-atomic persistent store for Vane's versioned `launch.toml` file.
#[derive(Clone)]
pub struct SettingsStore {
    path: PathBuf,
    committer: Arc<dyn AtomicCommitter>,
}

impl SettingsStore {
    /// Create a store targeting `path` using the native crash-atomic committer.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            committer: Arc::new(PlatformCommitter),
        }
    }

    /// Create a store with a custom [`AtomicCommitter`] (used for crash/fault tests).
    #[must_use]
    pub fn with_committer(path: PathBuf, committer: Arc<dyn AtomicCommitter>) -> Self {
        Self { path, committer }
    }

    /// Default per-user configuration file path (`launch.toml`).
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let base = std::env::var_os("APPDATA")
                .or_else(|| std::env::var_os("LOCALAPPDATA"))
                .map(PathBuf::from)?;
            Some(base.join("Vane").join("launch.toml"))
        }
        #[cfg(not(windows))]
        {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                })?;
            Some(base.join("vane").join("launch.toml"))
        }
    }

    /// Target file path managed by this store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load and validate `launch.toml`, preserving corrupt or unsupported files untouched aside.
    pub fn load(&self) -> Result<LoadOutcome, SettingsError> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(LoadOutcome::Defaults(LaunchSettings::default()));
            }
            Err(err) => return Err(SettingsError::Io(err)),
        };

        let mut bytes = Vec::new();
        let limit = (MAX_SETTINGS_BYTES + 1) as u64;
        file.take(limit).read_to_end(&mut bytes)?;

        if bytes.len() > MAX_SETTINGS_BYTES {
            return self.preserve_corrupt(format!(
                "settings file exceeds {MAX_SETTINGS_BYTES}-byte safety cap"
            ));
        }
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => return self.preserve_corrupt(format!("invalid UTF-8: {err}")),
        };
        let parsed: LaunchSettings = match toml::from_str(&text) {
            Ok(parsed) => parsed,
            Err(err) => return self.preserve_corrupt(format!("invalid TOML: {err}")),
        };
        if let Err(err) = parsed.validate() {
            return self.preserve_corrupt(err.to_string());
        }

        Ok(LoadOutcome::Loaded(parsed))
    }

    /// Validate and atomically save `settings` via a flushed same-folder temp file and replace.
    pub fn save(&self, settings: &LaunchSettings) -> Result<(), SettingsError> {
        settings.validate()?;
        let parent = self
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| SettingsError::MissingParentDir(self.path.clone()))?;
        fs::create_dir_all(parent)?;

        let payload = toml::to_string_pretty(settings)?;
        let (temp_path, mut temp_file) = create_unique_temp_file(parent)?;
        let mut guard = TempFileGuard::new(temp_path.clone());

        temp_file.write_all(payload.as_bytes())?;
        temp_file.flush()?;
        temp_file.sync_all()?;
        // Close the file handle before platform replace (required by Windows `ReplaceFileW`).
        drop(temp_file);

        match self.committer.commit_temp(&temp_path, &self.path) {
            Ok(()) => {
                guard.disarm();
                Ok(())
            }
            Err(err @ SettingsError::ReplacePreservedBoth { .. }) => {
                // Error 1177 requires keeping BOTH files intact on disk.
                guard.disarm();
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    fn preserve_corrupt(&self, reason: String) -> Result<LoadOutcome, SettingsError> {
        let backup_path = next_corrupt_backup_path(&self.path)?;
        fs::rename(&self.path, &backup_path)?;
        #[cfg(not(windows))]
        if let Some(parent) = self.path.parent() {
            let _ = sync_dir(parent);
        }
        Ok(LoadOutcome::CorruptPreserved {
            backup_path,
            defaults: LaunchSettings::default(),
            reason,
        })
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_temp_file(parent: &Path) -> Result<(PathBuf, File), SettingsError> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".launch.toml.tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(SettingsError::Io(err)),
        }
    }
    Err(SettingsError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temp file for launch.toml",
    )))
}

fn next_corrupt_backup_path(original: &Path) -> Result<PathBuf, SettingsError> {
    let parent = original
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| SettingsError::MissingParentDir(original.to_path_buf()))?;
    let stem = original
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("launch.toml");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    for suffix in 0..1024u32 {
        let name = if suffix == 0 {
            format!("{stem}.corrupt-{stamp}")
        } else {
            format!("{stem}.corrupt-{stamp}-{suffix}")
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(SettingsError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many preserved corrupt settings backups",
    )))
}

#[cfg(not(windows))]
fn sync_dir(dir: &Path) -> Result<(), SettingsError> {
    let handle = File::open(dir)?;
    handle.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn replace_file_windows(temp_path: &Path, target_path: &Path) -> Result<(), SettingsError> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, REPLACEFILE_WRITE_THROUGH,
        ReplaceFileW,
    };

    let wide_target: Vec<u16> = target_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let wide_temp: Vec<u16> = temp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    if target_path.exists() {
        // SAFETY: Both paths are NUL-terminated UTF-16; optional pointers are NULL.
        let replaced = unsafe {
            ReplaceFileW(
                wide_target.as_ptr(),
                wide_temp.as_ptr(),
                ptr::null(),
                REPLACEFILE_WRITE_THROUGH,
                ptr::null(),
                ptr::null(),
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        let code = err
            .raw_os_error()
            .and_then(|c| u32::try_from(c).ok())
            .unwrap_or(0);
        match classify_replace_error(code) {
            WindowsReplaceAction::FallbackMoveFileEx => {}
            WindowsReplaceAction::KeepBothFiles => {
                return Err(SettingsError::ReplacePreservedBoth {
                    target: target_path.to_path_buf(),
                    replacement: temp_path.to_path_buf(),
                });
            }
            WindowsReplaceAction::AbortKeepTarget(code) => {
                return Err(SettingsError::ReplaceFailed { code, source: err });
            }
        }
    }

    // SAFETY: Both paths are NUL-terminated UTF-16; atomic write-through replace (never TxF).
    let moved = unsafe {
        MoveFileExW(
            wide_temp.as_ptr(),
            wide_target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(SettingsError::Io(io::Error::last_os_error()));
    }
    Ok(())
}
