//! WCAG 2.2 AA contrast helpers over opaque and translucent layers.
//!
//! Used to verify that Vane's Deep Water light/dark palettes and signal amber accents
//! meet AA legibility (`>= 4.5:1` text, `>= 3.0:1` UI controls and borders) over any backdrop.

use gpui_kit::{Hsla, Rgba};

/// Minimum WCAG 2.2 AA contrast ratio for normal body and label text.
pub const MIN_TEXT_CONTRAST: f32 = 4.5;

/// Minimum WCAG 2.2 AA non-text contrast ratio for interactive controls, borders, and indicators.
pub const MIN_CONTROL_CONTRAST: f32 = 3.0;

/// Alpha-composite `top` over an opaque `bottom` surface.
#[must_use]
pub fn composite(top: Hsla, bottom: Rgba) -> Rgba {
    let top = Rgba::from(top);
    let mix = |t: f32, b: f32| t * top.a + b * (1.0 - top.a);
    Rgba {
        r: mix(top.r, bottom.r),
        g: mix(top.g, bottom.g),
        b: mix(top.b, bottom.b),
        a: 1.0,
    }
}

/// Compute WCAG relative luminance for an sRGB color in `[0.0, 1.0]`.
#[must_use]
pub fn luminance(color: Rgba) -> f32 {
    let linear = |value: f32| {
        if value <= 0.040_45 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// Compute WCAG contrast ratio between two opaque colors (`1.0` to `21.0`).
#[must_use]
pub fn ratio(a: Rgba, b: Rgba) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Return `true` when `ink` painted over `surface` meets WCAG AA text contrast (`>= 4.5:1`).
#[must_use]
pub fn meets_text_aa(ink: Hsla, surface: Rgba) -> bool {
    ratio(composite(ink, surface), surface) >= MIN_TEXT_CONTRAST
}

/// Return `true` when `control` painted over `surface` meets WCAG AA non-text contrast (`>= 3.0:1`).
#[must_use]
pub fn meets_control_aa(control: Hsla, surface: Rgba) -> bool {
    ratio(composite(control, surface), surface) >= MIN_CONTROL_CONTRAST
}
