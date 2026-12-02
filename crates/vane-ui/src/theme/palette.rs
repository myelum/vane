//! Deep Water neutrals (hue 225) and Vane signal amber (hue 66) semantic color tokens.
//!
//! This module is the sole source of color values in `vane-ui`; all views consume semantic
//! fields on [`Palette`] rather than raw color literals.

use gpui_kit::component::theme::oklch;
use gpui_kit::{Hsla, transparent_black, transparent_white};

use super::Mode;

const NEUTRAL_HUE: f32 = 225.0;
const AMBER_HUE: f32 = 66.0;
/// Translucent glass preserves sufficient panel opacity so text stays WCAG AA over any backdrop.
const GLASS_LIGHT_ALPHA: f32 = 0.90;
const GLASS_DARK_ALPHA: f32 = 0.89;

/// Complete semantic color palette for Vane surfaces, borders, text, and amber accents.
#[derive(Debug, Clone, PartialEq)]
pub struct Palette {
    /// Fully transparent fill matching the active theme polarity.
    pub clear: Hsla,
    /// Primary launcher panel background surface.
    pub panel: Hsla,
    /// Secondary chrome surface for the scope strip and footer.
    pub chrome: Hsla,
    /// Elevated split-pane surface for detail views.
    pub pane: Hsla,
    /// Opaque elevated surface for popovers, drawers, and status toasts.
    pub raised: Hsla,
    /// Inset well surface for icon tiles and keycaps.
    pub well: Hsla,
    /// Subtle interior divider border.
    pub hairline: Hsla,
    /// High-contrast interactive control border meeting WCAG 3.0:1 non-text contrast.
    pub control_border: Hsla,
    /// Outer window frame border.
    pub edge: Hsla,
    /// Subtle 1 px top highlight catch along the panel rim.
    pub specular: Hsla,
    /// Pointer hover fill for interactive rows and tabs.
    pub hover: Hsla,
    /// Active selection surface fill.
    pub selected: Hsla,
    /// Primary foreground text color.
    pub text: Hsla,
    /// Secondary muted foreground text and icon color.
    pub muted: Hsla,
    /// Vane signal amber accent for match highlights, carets, and selection bars.
    pub amber: Hsla,
    /// Soft tinted amber wash for active scope pills and badges.
    pub amber_wash: Hsla,
    /// Amber outline for focused borders and selected row rings.
    pub amber_line: Hsla,
    /// High-contrast foreground rendered on solid amber fills.
    pub on_amber: Hsla,
    /// Healthy/online status indicator color.
    pub success: Hsla,
    /// Degraded/offline status indicator color.
    pub warning: Hsla,
    /// Error status text and indicator color meeting WCAG AA contrast.
    pub danger: Hsla,
    /// Soft tinted error banner background wash.
    pub danger_wash: Hsla,
    /// High-contrast foreground rendered on solid danger fills (for example the close-button hover).
    pub on_danger: Hsla,
    /// Ambient drop shadow color.
    pub shadow: Hsla,
}

fn neutral(lightness: f32, chroma: f32) -> Hsla {
    oklch(lightness, chroma, NEUTRAL_HUE)
}

fn with_alpha(color: Hsla, a: f32) -> Hsla {
    Hsla { a, ..color }
}

fn white(a: f32) -> Hsla {
    with_alpha(oklch(1.0, 0.0, NEUTRAL_HUE), a)
}

fn black(a: f32) -> Hsla {
    with_alpha(oklch(0.0, 0.0, NEUTRAL_HUE), a)
}

impl Palette {
    /// Build the semantic palette for `mode` (Light or Dark) and optional frosted `glass` backdrop.
    #[must_use]
    pub fn new(mode: Mode, glass: bool) -> Self {
        let mut palette = match mode {
            Mode::Light => Self::light(),
            Mode::Dark => Self::dark(),
        };
        if glass {
            palette.apply_glass(mode);
        }
        palette
    }

    fn light() -> Self {
        let text = neutral(0.22, 0.014);
        let amber = oklch(0.47, 0.112, AMBER_HUE);
        let danger = oklch(0.46, 0.175, 25.0);
        Self {
            clear: transparent_white(),
            panel: neutral(0.985, 0.006),
            chrome: neutral(0.962, 0.010),
            pane: neutral(0.970, 0.009),
            raised: neutral(0.998, 0.0),
            well: neutral(0.945, 0.012),
            hairline: neutral(0.89, 0.014),
            control_border: neutral(0.55, 0.018),
            edge: neutral(0.80, 0.016),
            specular: white(0.90),
            hover: with_alpha(text, 0.045),
            selected: with_alpha(text, 0.075),
            text,
            muted: neutral(0.455, 0.017),
            amber,
            amber_wash: with_alpha(amber, 0.12),
            amber_line: with_alpha(amber, 0.55),
            on_amber: oklch(0.99, 0.012, AMBER_HUE),
            success: oklch(0.48, 0.108, 160.0),
            warning: oklch(0.496, 0.102, 80.0),
            danger,
            danger_wash: with_alpha(danger, 0.10),
            on_danger: oklch(0.99, 0.008, 25.0),
            shadow: black(0.20),
        }
    }

    fn dark() -> Self {
        let text = neutral(0.938, 0.014);
        let amber = oklch(0.80, 0.135, AMBER_HUE);
        let danger = oklch(0.77, 0.145, 25.0);
        Self {
            clear: transparent_black(),
            panel: neutral(0.222, 0.014),
            chrome: neutral(0.195, 0.014),
            pane: neutral(0.238, 0.014),
            raised: neutral(0.27, 0.015),
            well: neutral(0.185, 0.013),
            hairline: neutral(0.33, 0.014),
            control_border: neutral(0.70, 0.018),
            edge: neutral(0.42, 0.016),
            specular: white(0.08),
            hover: with_alpha(text, 0.05),
            selected: with_alpha(text, 0.09),
            text,
            muted: neutral(0.77, 0.017),
            amber,
            amber_wash: with_alpha(amber, 0.14),
            amber_line: with_alpha(amber, 0.55),
            on_amber: oklch(0.22, 0.035, AMBER_HUE),
            success: oklch(0.85, 0.13, 160.0),
            warning: oklch(0.82, 0.13, 80.0),
            danger,
            danger_wash: with_alpha(danger, 0.14),
            on_danger: oklch(0.22, 0.03, 25.0),
            shadow: black(0.45),
        }
    }

    fn apply_glass(&mut self, mode: Mode) {
        let (opacity, chrome, pane, well, hairline, edge, specular) = match mode {
            Mode::Light => (
                GLASS_LIGHT_ALPHA,
                black(0.028),
                white(0.30),
                black(0.045),
                with_alpha(self.text, 0.10),
                white(0.55),
                white(0.95),
            ),
            Mode::Dark => (
                GLASS_DARK_ALPHA,
                black(0.20),
                white(0.012),
                black(0.22),
                with_alpha(self.text, 0.10),
                white(0.14),
                white(0.16),
            ),
        };
        self.panel = with_alpha(self.panel, opacity);
        self.chrome = chrome;
        self.pane = pane;
        self.well = well;
        self.hairline = hairline;
        self.edge = edge;
        self.specular = specular;
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Hsla, Rgba};

    use super::Palette;
    use crate::theme::Mode;

    const WHITE: Rgba = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    const BLACK: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };

    fn composite(top: Hsla, bottom: Rgba) -> Rgba {
        let top = Rgba::from(top);
        let mix = |t: f32, b: f32| t * top.a + b * (1.0 - top.a);
        Rgba {
            r: mix(top.r, bottom.r),
            g: mix(top.g, bottom.g),
            b: mix(top.b, bottom.b),
            a: 1.0,
        }
    }

    fn luminance(color: Rgba) -> f32 {
        let channel = |value: f32| {
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
    }

    fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn assert_surface_contrast(
        surface_name: &str,
        surface: Rgba,
        inks: [(&str, Hsla); 3],
        mode: Mode,
        glass: bool,
    ) {
        for (ink_name, ink) in inks {
            let ratio = contrast_ratio(composite(ink, surface), surface);
            assert!(
                ratio >= 4.5,
                "{ink_name} on {surface_name} ({mode:?}, glass={glass}) contrast {ratio:.2} < 4.5"
            );
        }
    }

    fn assert_palette_readable(p: &Palette, mode: Mode, glass: bool) {
        let inks = [("text", p.text), ("muted", p.muted), ("amber", p.amber)];
        for backdrop in [WHITE, BLACK] {
            let panel = composite(p.panel, backdrop);
            let surfaces = [
                ("panel", panel),
                ("chrome", composite(p.chrome, panel)),
                ("pane", composite(p.pane, panel)),
                ("well", composite(p.well, composite(p.pane, panel))),
                ("selected", composite(p.selected, panel)),
                ("raised", composite(p.raised, panel)),
            ];
            for (surface_name, surface) in surfaces {
                assert_surface_contrast(surface_name, surface, inks, mode, glass);
            }
        }
        let danger_bg = composite(p.danger, composite(p.panel, WHITE));
        let on_danger_ratio = contrast_ratio(composite(p.on_danger, danger_bg), danger_bg);
        assert!(
            on_danger_ratio >= 4.5,
            "on_danger ({mode:?}, glass={glass}) contrast {on_danger_ratio:.2} < 4.5"
        );
        let amber_bg = composite(p.amber, composite(p.panel, WHITE));
        let on_amber_ratio = contrast_ratio(composite(p.on_amber, amber_bg), amber_bg);
        assert!(
            on_amber_ratio >= 4.5,
            "on_amber ({mode:?}, glass={glass}) contrast {on_amber_ratio:.2} < 4.5"
        );
    }

    #[test]
    fn light_and_dark_palettes_meet_wcag_aa_over_all_surfaces() {
        for mode in [Mode::Light, Mode::Dark] {
            for glass in [false, true] {
                let palette = Palette::new(mode, glass);
                assert_palette_readable(&palette, mode, glass);
            }
        }
    }
}
