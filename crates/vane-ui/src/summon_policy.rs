//! Pure DPI-aware monitor centering and global hotkey conflict-fallback policy.
//!
//! Decoupled from GPUI window wiring so geometry and registration state machines
//! stay compact, deterministic, and easy to verify independently.

use crate::l10n;

/// Standard Windows baseline DPI (100% display scale).
pub const BASE_DPI: u32 = 96;
/// Preferred global summon shortcut label (`Alt+Space`).
pub const PREFERRED_HOTKEY_LABEL: &str = "Alt+Space";
/// Fallback global summon shortcut label (`Ctrl+Alt+Space`).
pub const FALLBACK_HOTKEY_LABEL: &str = "Ctrl+Alt+Space";

/// Opaque native platform window handle (`HWND` on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeWindowHandle(pub usize);

/// Physical-pixel screen rectangle in virtual desktop coordinates (may be negative on left monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectPx {
    /// Left edge in physical pixels.
    pub x: i32,
    /// Top edge in physical pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: i32,
    /// Height in physical pixels.
    pub height: i32,
}

/// Work area and effective DPI of the invoking monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorWorkArea {
    /// Usable monitor rectangle excluding taskbar and docked appbars, in physical pixels.
    pub work_area: RectPx,
    /// Effective monitor DPI (`96` = 100%, `144` = 150%, `192` = 200%).
    pub dpi: u32,
}

/// Center a logical `width x height` window inside `monitor`'s work area using DPI scaling.
///
/// Scales logical pixels by `monitor.dpi / 96.0`, clamps window dimensions so they never
/// exceed the monitor work area, and handles negative multi-monitor coordinates safely.
#[must_use]
pub fn center_on_monitor(
    monitor: MonitorWorkArea,
    logical_width: f32,
    logical_height: f32,
) -> RectPx {
    let dpi = monitor.dpi.max(BASE_DPI / 2) as f64;
    let scale = dpi / f64::from(BASE_DPI);
    let area = monitor.work_area;
    let max_w = area.width.max(1);
    let max_h = area.height.max(1);

    let desired_w = (f64::from(logical_width.max(1.0)) * scale).round() as i64;
    let desired_h = (f64::from(logical_height.max(1.0)) * scale).round() as i64;

    let width = desired_w.clamp(1, i64::from(max_w)) as i32;
    let height = desired_h.clamp(1, i64::from(max_h)) as i32;

    let x = i64::from(area.x) + (i64::from(max_w) - i64::from(width)) / 2;
    let y = i64::from(area.y) + (i64::from(max_h) - i64::from(height)) / 2;

    RectPx {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width,
        height,
    }
}

/// Global summon shortcut slot evaluated during registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyChoice {
    /// Default shortcut (`Alt+Space`).
    Primary,
    /// Conflict fallback shortcut (`Ctrl+Alt+Space`).
    Fallback,
}

impl HotkeyChoice {
    /// Human-readable shortcut chord label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Primary => PREFERRED_HOTKEY_LABEL,
            Self::Fallback => FALLBACK_HOTKEY_LABEL,
        }
    }
}

/// Raw outcome of one OS global hotkey registration attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAttempt {
    /// Operating system registered the shortcut cleanly.
    Registered,
    /// Another application already holds the shortcut (`ERROR_HOTKEY_ALREADY_REGISTERED`).
    AlreadyRegistered,
    /// Registration failed with another OS error code.
    Failed(u32),
}

/// Final resolved global shortcut registration state surfaced to the launcher UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyRegistration {
    /// Requested shortcut registered without conflict.
    Registered(HotkeyChoice),
    /// Primary shortcut conflicted with another app; fallback shortcut registered instead.
    ConflictFallback {
        /// Preferred shortcut that was already held.
        preferred: &'static str,
        /// Active fallback shortcut registered in its place.
        active: &'static str,
    },
    /// Neither primary nor fallback shortcut could be registered.
    Unavailable,
}

/// Attempt primary `Alt+Space` first, falling back to `Ctrl+Alt+Space` on conflict or failure.
pub fn resolve_hotkey_registration<F>(mut try_register: F) -> HotkeyRegistration
where
    F: FnMut(HotkeyChoice) -> HotkeyAttempt,
{
    match try_register(HotkeyChoice::Primary) {
        HotkeyAttempt::Registered => HotkeyRegistration::Registered(HotkeyChoice::Primary),
        HotkeyAttempt::AlreadyRegistered => match try_register(HotkeyChoice::Fallback) {
            HotkeyAttempt::Registered => HotkeyRegistration::ConflictFallback {
                preferred: PREFERRED_HOTKEY_LABEL,
                active: FALLBACK_HOTKEY_LABEL,
            },
            HotkeyAttempt::AlreadyRegistered | HotkeyAttempt::Failed(_) => {
                HotkeyRegistration::Unavailable
            }
        },
        HotkeyAttempt::Failed(_) => match try_register(HotkeyChoice::Fallback) {
            HotkeyAttempt::Registered => HotkeyRegistration::Registered(HotkeyChoice::Fallback),
            HotkeyAttempt::AlreadyRegistered | HotkeyAttempt::Failed(_) => {
                HotkeyRegistration::Unavailable
            }
        },
    }
}

/// Format a localized footer notice for a hotkey conflict or unavailability, if applicable.
#[must_use]
pub fn hotkey_notice(registration: &HotkeyRegistration) -> Option<String> {
    match registration {
        HotkeyRegistration::Registered(HotkeyChoice::Primary) => None,
        HotkeyRegistration::Registered(HotkeyChoice::Fallback) => Some(l10n::format(
            "hotkey-fallback",
            &[("shortcut", FALLBACK_HOTKEY_LABEL)],
        )),
        HotkeyRegistration::ConflictFallback { active, .. } => {
            Some(l10n::format("hotkey-fallback", &[("shortcut", active)]))
        }
        HotkeyRegistration::Unavailable => Some(l10n::text("hotkey-unavailable")),
    }
}
