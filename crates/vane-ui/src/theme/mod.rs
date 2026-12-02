//! Deep Water light/dark theme management, accessibility precedence, and Vane amber tokens.
//!
//! Mirrors Vane semantic tokens into `gpui-kit` while preserving platform system fonts and
//! guaranteeing that OS accessibility overrides (High Contrast, Reduced Transparency,
//! Reduced Motion) always take precedence over user cosmetic preferences.

pub mod contrast;
pub mod metrics;
pub mod motion;
pub mod palette;

use std::time::Duration;

use gpui_kit::component::input::CursorBlink;
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::{App, Global, WindowAppearance, WindowBackgroundAppearance};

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

/// Preferred native window backdrop material when allowed by OS accessibility and compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackdropPreference {
    /// Solid opaque matte surface tokens.
    #[default]
    Opaque,
    /// DWM Acrylic blurred translucent backdrop.
    Acrylic,
    /// Windows 11 Mica desktop-tinted backdrop.
    Mica,
    /// Windows 11 Mica Alt backdrop.
    MicaAlt,
}

impl BackdropPreference {
    /// Map this backdrop preference into GPUI's native `WindowBackgroundAppearance`.
    #[must_use]
    pub const fn to_window_background(self) -> WindowBackgroundAppearance {
        match self {
            Self::Opaque => WindowBackgroundAppearance::Opaque,
            Self::Acrylic => WindowBackgroundAppearance::Blurred,
            Self::Mica => WindowBackgroundAppearance::MicaBackdrop,
            Self::MicaAlt => WindowBackgroundAppearance::MicaAltBackdrop,
        }
    }
}

/// Operating-system accessibility and compositor constraints.
///
/// System accessibility flags always override user cosmetic preferences (Decision D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SystemAccessibility {
    /// High Contrast theme mode is active (forces opaque matte surfaces).
    pub high_contrast: bool,
    /// Transparency effects are disabled in OS settings (forces opaque matte surfaces).
    pub reduced_transparency: bool,
    /// Client-area animation effects are disabled in OS settings (disables motion).
    pub reduced_motion: bool,
    /// Native compositor supports DWM Acrylic/Mica backdrops.
    pub backdrop_supported: bool,
}

/// Combined user cosmetic preferences and OS accessibility overrides for the launcher panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Appearance {
    /// Selected light, dark, or system theme preference.
    pub choice: ThemeChoice,
    /// User-preferred backdrop material (overridden to `Opaque` by accessibility/support gates).
    pub backdrop: BackdropPreference,
    /// User opt-in to reduced motion (combined via OR with `accessibility.reduced_motion`).
    pub user_reduce_motion: bool,
    /// Operating-system accessibility and compositor overrides.
    pub accessibility: SystemAccessibility,
}

impl Appearance {
    /// Return a copy of this appearance with refreshed OS `accessibility` flags.
    #[must_use]
    pub const fn with_accessibility(mut self, accessibility: SystemAccessibility) -> Self {
        self.accessibility = accessibility;
        self
    }

    /// Resolve the active backdrop after enforcing OS High Contrast, Reduced Transparency,
    /// and compositor support precedence.
    #[must_use]
    pub const fn effective_backdrop(self) -> BackdropPreference {
        if self.accessibility.high_contrast
            || self.accessibility.reduced_transparency
            || !self.accessibility.backdrop_supported
        {
            return BackdropPreference::Opaque;
        }
        self.backdrop
    }

    /// `true` when translucent glass tokens may be used (false under matte/a11y fallback).
    #[must_use]
    pub const fn glass_active(self) -> bool {
        !matches!(self.effective_backdrop(), BackdropPreference::Opaque)
    }

    /// `true` when animations must be disabled (system accessibility overrides user preference).
    #[must_use]
    pub const fn reduce_motion_active(self) -> bool {
        self.accessibility.reduced_motion || self.user_reduce_motion
    }

    /// Resolve GPUI's native `WindowBackgroundAppearance` respecting accessibility precedence.
    ///
    /// When the panel surface itself is forced to opaque matte (`effective_backdrop() == Opaque`)
    /// while DWM composition is active (`backdrop_supported`), keep the DirectComposition clear
    /// target transparent (`WindowBackgroundAppearance::Transparent`) so the 4 outer corners
    /// outside the rounded panel border stay transparent instead of showing white clear pixels.
    #[must_use]
    pub const fn window_background(self) -> WindowBackgroundAppearance {
        match self.effective_backdrop() {
            BackdropPreference::Opaque if self.accessibility.backdrop_supported => {
                WindowBackgroundAppearance::Transparent
            }
            backdrop => backdrop.to_window_background(),
        }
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

/// Resolve and apply `appearance` against the current OS window appearance and motion settings.
pub fn prepare_theme(appearance: Appearance, cx: &mut App) {
    let mode = appearance.mode(Mode::of(cx.window_appearance()));
    cx.set_reduce_motion(appearance.reduce_motion_active());
    apply(mode, appearance.glass_active(), cx);
}
