//! Deep Water light/dark theme management and Vane amber accent tokens.
//!
//! Mirrors Vane semantic tokens into `gpui-kit` while preserving platform system fonts.

pub mod metrics;
pub mod palette;

use std::time::Duration;

use gpui_kit::component::input::CursorBlink;
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::{App, Global, WindowAppearance};

pub use palette::Palette;

/// Carets blink gently and settle after 5 seconds so an idle launcher stays quiet.
const CARET_BLINK: CursorBlink =
    CursorBlink::blinking(Duration::from_millis(500)).with_idle_timeout(Duration::from_secs(5));

/// User preference for light, dark, or system-matched theme polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    /// Follow the operating system appearance.
    #[default]
    System,
    /// Always use Deep Water Light.
    Light,
    /// Always use Deep Water Dark.
    Dark,
}

impl ThemeChoice {
    /// Cycle System -> Light -> Dark -> System.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }
}

/// Resolved concrete theme polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Deep Water Light.
    Light,
    /// Deep Water Dark.
    Dark,
}

impl Mode {
    /// Map GPUI's window appearance into Vane's concrete polarity.
    #[must_use]
    pub const fn of(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::Light,
        }
    }
}

/// Combined user and accessibility appearance settings for the launcher panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appearance {
    /// Selected light, dark, or system theme preference.
    pub choice: ThemeChoice,
    /// Whether translucent backdrop surfaces are preferred.
    pub glass: bool,
    /// Whether reduced motion is active.
    pub reduce_motion: bool,
    /// System high-contrast or reduced-transparency override forcing opaque surfaces.
    pub transparency_blocked: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            choice: ThemeChoice::System,
            glass: false,
            reduce_motion: false,
            transparency_blocked: false,
        }
    }
}

impl Appearance {
    /// `true` when translucent glass surfaces may be used.
    #[must_use]
    pub const fn glass_active(self) -> bool {
        self.glass && !self.transparency_blocked
    }

    /// Resolve the active polarity against the current OS `system` polarity.
    #[must_use]
    pub const fn mode(self, system: Mode) -> Mode {
        match self.choice {
            ThemeChoice::System => system,
            ThemeChoice::Light => Mode::Light,
            ThemeChoice::Dark => Mode::Dark,
        }
    }
}

/// Active theme stored as a GPUI global and read by panel views.
#[derive(Clone)]
pub struct VaneTheme {
    /// Active light or dark polarity.
    pub mode: Mode,
    /// Whether frosted glass tokens are active.
    pub glass: bool,
    /// Resolved semantic color palette.
    pub palette: Palette,
}

impl Global for VaneTheme {}

impl VaneTheme {
    /// Read the active theme global, defaulting to opaque Deep Water Light if uninitialized.
    #[must_use]
    pub fn get(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_else(|| Self {
            mode: Mode::Light,
            glass: false,
            palette: Palette::new(Mode::Light, false),
        })
    }
}

/// Install `VaneTheme` and synchronize `gpui-kit` component colors while keeping system fonts.
pub fn apply(mode: Mode, glass: bool, cx: &mut App) {
    let palette = Palette::new(mode, glass);
    cx.set_global(VaneTheme {
        mode,
        glass,
        palette: palette.clone(),
    });
    let kit_mode = match mode {
        Mode::Light => ThemeMode::Light,
        Mode::Dark => ThemeMode::Dark,
    };
    KitTheme::change(kit_mode, None, cx);
    KitTheme::update(cx, move |kit| {
        kit.radius = metrics::RADIUS_SM;
        kit.shadow = false;
        kit.cursor_blink = CARET_BLINK;
        let colors = &mut kit.colors;
        colors.background = palette.clear;
        colors.foreground = palette.text;
        colors.muted_foreground = palette.muted;
        colors.caret = palette.amber;
        colors.selection = palette.amber_wash;
        colors.border = palette.hairline;
        colors.input = palette.hairline;
        colors.ring = palette.amber_line;
    });
    cx.refresh_windows();
}

/// Resolve and apply `appearance` against the current OS window appearance.
pub fn prepare_theme(appearance: Appearance, cx: &mut App) {
    let mode = appearance.mode(Mode::of(cx.window_appearance()));
    apply(mode, appearance.glass_active(), cx);
}
