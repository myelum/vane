//! Validated hotkey bindings and transactional global hotkey rebinding.
//!
//! Always registers the replacement hotkey under a fresh handle BEFORE saving or
//! unregistering the active hotkey so a conflict, OS failure, or failed disk save
//! never leaves the resident launcher without a working summon shortcut.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::store::{LaunchSettings, SettingsError, SettingsStore};

/// Modifier flags composing a global summon shortcut chord.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HotkeyModifiers {
    /// Control key modifier.
    pub ctrl: bool,
    /// Alt key modifier.
    pub alt: bool,
    /// Shift key modifier.
    pub shift: bool,
    /// Windows / Super key modifier.
    pub win: bool,
}

impl HotkeyModifiers {
    /// `true` when at least one modifier key is active.
    #[must_use]
    pub const fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }
}

/// Primary trigger key paired with [`HotkeyModifiers`] in a [`HotkeyBinding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    /// Space bar (`VK_SPACE`).
    Space,
    /// Uppercase ASCII letter `A`..=`Z`.
    Letter(char),
    /// ASCII decimal digit `0`..=`9`.
    Digit(char),
    /// Function key `F1`..=`F12`.
    Function(u8),
}

impl HotkeyKey {
    /// Map this key to its Windows virtual-key code (`VK_*`).
    #[must_use]
    pub const fn virtual_key(self) -> u32 {
        match self {
            Self::Space => 0x20,
            Self::Letter(ch) | Self::Digit(ch) => ch as u32,
            Self::Function(num) => 0x70 + (num.saturating_sub(1) as u32),
        }
    }

    /// Return `true` when this key represents an allowed trigger key.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        match self {
            Self::Space => true,
            Self::Letter(ch) => ch.is_ascii_uppercase(),
            Self::Digit(ch) => ch.is_ascii_digit(),
            Self::Function(num) => num >= 1 && num <= 12,
        }
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Space => f.write_str("Space"),
            Self::Letter(ch) | Self::Digit(ch) => write!(f, "{ch}"),
            Self::Function(num) => write!(f, "F{num}"),
        }
    }
}

/// Validated global summon hotkey chord (such as `Alt+Space` or `Ctrl+Alt+Space`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyBinding {
    /// Required modifier flags (at least one must be set).
    pub modifiers: HotkeyModifiers,
    /// Trigger key activated with [`Self::modifiers`].
    pub key: HotkeyKey,
}

impl HotkeyBinding {
    /// Default primary summon shortcut (`Alt+Space`).
    #[must_use]
    pub const fn primary_default() -> Self {
        Self {
            modifiers: HotkeyModifiers {
                ctrl: false,
                alt: true,
                shift: false,
                win: false,
            },
            key: HotkeyKey::Space,
        }
    }

    /// Default conflict-fallback summon shortcut (`Ctrl+Alt+Space`).
    #[must_use]
    pub const fn fallback_default() -> Self {
        Self {
            modifiers: HotkeyModifiers {
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
            },
            key: HotkeyKey::Space,
        }
    }

    /// Validate that this chord has at least one modifier and an allowed trigger key.
    pub const fn validate(self) -> Result<(), HotkeyRegError> {
        if !self.modifiers.any() || !self.key.is_valid() {
            return Err(HotkeyRegError::InvalidBinding);
        }
        Ok(())
    }
}

impl Default for HotkeyBinding {
    fn default() -> Self {
        Self::primary_default()
    }
}

impl fmt::Display for HotkeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = [
            (self.modifiers.ctrl, "Ctrl"),
            (self.modifiers.alt, "Alt"),
            (self.modifiers.shift, "Shift"),
            (self.modifiers.win, "Win"),
        ];
        for (enabled, label) in parts {
            if enabled {
                f.write_str(label)?;
                f.write_str("+")?;
            }
        }
        write!(f, "{}", self.key)
    }
}

/// Error returned while parsing a human-readable hotkey string (e.g. from `launch.toml`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyParseError {
    /// Input string was empty or whitespace-only.
    #[error("hotkey string is empty")]
    Empty,
    /// Binding omitted a required modifier key (`Ctrl`, `Alt`, `Shift`, or `Win`).
    #[error("hotkey must include at least one modifier")]
    MissingModifier,
    /// Binding omitted a trigger key after modifiers.
    #[error("hotkey must include a trigger key")]
    MissingKey,
    /// Same modifier appeared more than once.
    #[error("duplicate modifier `{0}` in hotkey")]
    DuplicateModifier(String),
    /// Multiple trigger keys were supplied in one chord.
    #[error("multiple trigger keys in hotkey")]
    MultipleKeys,
    /// Token was not a recognized modifier or key.
    #[error("unknown hotkey token `{0}`")]
    UnknownToken(String),
}

impl FromStr for HotkeyBinding {
    type Err = HotkeyParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HotkeyParseError::Empty);
        }
        let mut modifiers = HotkeyModifiers::default();
        let mut key: Option<HotkeyKey> = None;

        for token in trimmed.split('+').map(str::trim) {
            if token.is_empty() {
                return Err(HotkeyParseError::UnknownToken(String::new()));
            }
            if apply_modifier(&mut modifiers, token)? {
                continue;
            }
            let parsed_key = parse_key_token(token)?;
            if key.replace(parsed_key).is_some() {
                return Err(HotkeyParseError::MultipleKeys);
            }
        }

        let key = key.ok_or(HotkeyParseError::MissingKey)?;
        if !modifiers.any() {
            return Err(HotkeyParseError::MissingModifier);
        }
        Ok(Self { modifiers, key })
    }
}

impl Serialize for HotkeyBinding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for HotkeyBinding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<Self>().map_err(de::Error::custom)
    }
}

/// Opaque handle representing one registered OS global hotkey slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HotkeyHandle(pub i32);

/// Errors returned by a platform [`HotkeyRegistrar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyRegError {
    /// Another application already holds the requested shortcut chord.
    #[error("hotkey is already registered by another application")]
    AlreadyRegistered,
    /// Shortcut chord is invalid or reserved by the operating system.
    #[error("hotkey binding is invalid or reserved")]
    InvalidBinding,
    /// Global hotkey listener thread failed to start or is unavailable.
    #[error("global hotkey listener is unavailable")]
    ListenerUnavailable,
    /// Operating system rejected registration with an error code.
    #[error("OS hotkey registration failed (code {0})")]
    OsError(u32),
}

/// Platform global hotkey registrar supporting distinct slot IDs for transactional rebinding.
pub trait HotkeyRegistrar {
    /// Register `binding` under a fresh slot handle without disturbing existing handles.
    fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError>;

    /// Unregister a previously active slot handle.
    fn unregister(&mut self, handle: HotkeyHandle) -> Result<(), HotkeyRegError>;
}

/// Registrar used when the platform global hotkey listener failed to start.
///
/// Always fails closed with [`HotkeyRegError::ListenerUnavailable`] so Workbench never
/// falsely claims a shortcut is registered.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableHotkeyRegistrar;

impl HotkeyRegistrar for UnavailableHotkeyRegistrar {
    fn register(&mut self, _binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
        Err(HotkeyRegError::ListenerUnavailable)
    }

    fn unregister(&mut self, _handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
        Err(HotkeyRegError::ListenerUnavailable)
    }
}

/// Result of a transactional hotkey rebind operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindOutcome {
    /// Candidate matched the already-registered active shortcut; no OS or disk change was needed.
    Unchanged(HotkeyBinding),
    /// Candidate registered cleanly from a previously unregistered state.
    Registered(HotkeyBinding),
    /// Candidate registered cleanly (and saved, if persisted) before retiring `previous`.
    Rebound {
        /// Shortcut that was active before the rebind.
        previous: HotkeyBinding,
        /// Newly active shortcut now registered with the OS.
        active: HotkeyBinding,
    },
}

/// Errors produced during transactional hotkey rebinding.
#[derive(Debug, thiserror::Error)]
pub enum RebindError {
    /// Replacement hotkey could not be registered; any previous binding remains active untouched.
    #[error("could not register `{attempted}`: {source}")]
    RegisterFailed {
        /// Replacement shortcut that failed to register.
        attempted: HotkeyBinding,
        /// Previous working shortcut that remained active, if any was registered.
        kept: Option<HotkeyBinding>,
        /// Underlying registrar failure.
        #[source]
        source: HotkeyRegError,
    },
    /// Settings store failed to save; replacement hotkey was rolled back and any previous kept.
    #[error("could not persist `{attempted}`: {source}")]
    PersistFailed {
        /// Replacement shortcut that was rolled back.
        attempted: HotkeyBinding,
        /// Previous working shortcut that remained active, if any was registered.
        kept: Option<HotkeyBinding>,
        /// Underlying settings store error.
        #[source]
        source: SettingsError,
    },
}

/// Stateful coordinator executing register-before-unregister transactional hotkey rebinds.
#[derive(Debug)]
pub struct HotkeyRebinder {
    active_binding: HotkeyBinding,
    active_handle: Option<HotkeyHandle>,
}

impl HotkeyRebinder {
    /// Create a rebinder seeded with an already-active OS registration handle.
    #[must_use]
    pub const fn from_active(binding: HotkeyBinding, handle: HotkeyHandle) -> Self {
        Self {
            active_binding: binding,
            active_handle: Some(handle),
        }
    }

    /// Create a rebinder in an explicit unregistered state (startup registration failed or pending).
    #[must_use]
    pub const fn unregistered(desired: HotkeyBinding) -> Self {
        Self {
            active_binding: desired,
            active_handle: None,
        }
    }

    /// Register `initial` on `registrar` and return a rebinder tracking the active slot.
    pub fn register_initial<R: HotkeyRegistrar>(
        registrar: &mut R,
        initial: HotkeyBinding,
    ) -> Result<Self, HotkeyRegError> {
        initial.validate()?;
        let handle = registrar.register(initial)?;
        Ok(Self::from_active(initial, handle))
    }

    /// Last configured or active global summon shortcut chord.
    #[must_use]
    pub const fn active_binding(&self) -> HotkeyBinding {
        self.active_binding
    }

    /// Currently registered global summon shortcut, or `None` when unregistered/unavailable.
    #[must_use]
    pub const fn registered_binding(&self) -> Option<HotkeyBinding> {
        if self.active_handle.is_some() {
            Some(self.active_binding)
        } else {
            None
        }
    }

    /// `true` when an OS global hotkey slot is confirmed registered.
    #[must_use]
    pub const fn is_registered(&self) -> bool {
        self.active_handle.is_some()
    }

    /// Currently registered OS hotkey handle, if active.
    #[must_use]
    pub const fn active_handle(&self) -> Option<HotkeyHandle> {
        self.active_handle
    }

    /// Transactionally rebind to `candidate` in memory: register new FIRST, then unregister old.
    pub fn rebind<R: HotkeyRegistrar>(
        &mut self,
        registrar: &mut R,
        candidate: HotkeyBinding,
    ) -> Result<RebindOutcome, RebindError> {
        self.validate_candidate(candidate)?;
        if self.active_handle.is_some() && candidate == self.active_binding {
            return Ok(RebindOutcome::Unchanged(candidate));
        }

        let new_handle =
            registrar
                .register(candidate)
                .map_err(|source| RebindError::RegisterFailed {
                    attempted: candidate,
                    kept: self.registered_binding(),
                    source,
                })?;

        Ok(self.commit_new_handle(registrar, candidate, new_handle))
    }

    /// Transactionally register `candidate`, persist `settings` atomically, and only then
    /// unregister the previous hotkey. Rolls back `candidate` if saving fails.
    pub fn rebind_and_save<R: HotkeyRegistrar>(
        &mut self,
        registrar: &mut R,
        store: &SettingsStore,
        settings: &mut LaunchSettings,
        candidate: HotkeyBinding,
    ) -> Result<RebindOutcome, RebindError> {
        self.validate_candidate(candidate)?;
        if self.active_handle.is_some() && candidate == self.active_binding {
            return Ok(RebindOutcome::Unchanged(candidate));
        }

        // Step 1: Register replacement BEFORE touching disk or retiring the old slot.
        let new_handle =
            registrar
                .register(candidate)
                .map_err(|source| RebindError::RegisterFailed {
                    attempted: candidate,
                    kept: self.registered_binding(),
                    source,
                })?;

        // Step 2: Persist updated settings; roll back the new slot if persistence fails.
        let mut updated = settings.clone();
        updated.hotkey = candidate;
        if let Err(source) = store.save(&updated) {
            if let Err(rollback_err) = registrar.unregister(new_handle) {
                tracing::warn!(%rollback_err, "failed to roll back hotkey after save error");
            }
            return Err(RebindError::PersistFailed {
                attempted: candidate,
                kept: self.registered_binding(),
                source,
            });
        }

        // Step 3: Commit in memory and retire the previous slot now that both OS & disk succeeded.
        settings.hotkey = candidate;
        Ok(self.commit_new_handle(registrar, candidate, new_handle))
    }

    fn validate_candidate(&self, candidate: HotkeyBinding) -> Result<(), RebindError> {
        candidate
            .validate()
            .map_err(|source| RebindError::RegisterFailed {
                attempted: candidate,
                kept: self.registered_binding(),
                source,
            })
    }

    fn commit_new_handle<R: HotkeyRegistrar>(
        &mut self,
        registrar: &mut R,
        candidate: HotkeyBinding,
        new_handle: HotkeyHandle,
    ) -> RebindOutcome {
        let had_previous = self.active_handle.replace(new_handle);
        let previous = self.active_binding;
        self.active_binding = candidate;
        if let Some(old_handle) = had_previous {
            if let Err(error) = registrar.unregister(old_handle) {
                tracing::warn!(%error, "could not unregister previous hotkey slot");
            }
            RebindOutcome::Rebound {
                previous,
                active: candidate,
            }
        } else {
            RebindOutcome::Registered(candidate)
        }
    }
}

fn apply_modifier(modifiers: &mut HotkeyModifiers, token: &str) -> Result<bool, HotkeyParseError> {
    let slot = if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
        &mut modifiers.ctrl
    } else if token.eq_ignore_ascii_case("alt") {
        &mut modifiers.alt
    } else if token.eq_ignore_ascii_case("shift") {
        &mut modifiers.shift
    } else if token.eq_ignore_ascii_case("win") || token.eq_ignore_ascii_case("super") {
        &mut modifiers.win
    } else {
        return Ok(false);
    };

    if *slot {
        return Err(HotkeyParseError::DuplicateModifier(token.to_owned()));
    }
    *slot = true;
    Ok(true)
}

fn parse_key_token(token: &str) -> Result<HotkeyKey, HotkeyParseError> {
    if token.eq_ignore_ascii_case("space") {
        return Ok(HotkeyKey::Space);
    }
    let bytes = token.as_bytes();
    if bytes.len() == 1 {
        let ch = bytes[0] as char;
        if ch.is_ascii_alphabetic() {
            return Ok(HotkeyKey::Letter(ch.to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Ok(HotkeyKey::Digit(ch));
        }
    }
    if (bytes.len() == 2 || bytes.len() == 3) && (bytes[0] == b'f' || bytes[0] == b'F') {
        let num = token[1..]
            .parse::<u8>()
            .map_err(|_| HotkeyParseError::UnknownToken(token.to_owned()))?;
        if (1..=12).contains(&num) {
            return Ok(HotkeyKey::Function(num));
        }
    }
    Err(HotkeyParseError::UnknownToken(token.to_owned()))
}
