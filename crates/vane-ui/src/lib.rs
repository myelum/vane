//! GPUI interface layer for Vane.
//!
//! Wraps `gpui-kit` and uses system fonts with bundled component icons from `gpui-kit-assets`.

pub mod l10n;
pub mod panel;
pub mod theme;

use gpui_kit::AssetSource;
use gpui_kit::assets::Assets;

/// Return the default asset source backed by `gpui-kit-assets`.
#[must_use]
pub fn default_assets() -> Assets {
    Assets
}

/// Return the formatted version banner exposed through the UI layer.
#[must_use]
pub fn ui_version_banner() -> String {
    vane_core::version_line()
}

/// Count default icon entries bundled in `gpui-kit-assets` (smoke helper).
pub fn bundled_icon_count() -> gpui_kit::Result<usize> {
    let icons = default_assets().list("icons")?;
    Ok(icons.len())
}

#[cfg(test)]
mod tests {
    use super::{bundled_icon_count, ui_version_banner};

    #[test]
    fn ui_banner_matches_core_version_line() {
        assert_eq!(ui_version_banner(), vane_core::version_line());
    }

    #[test]
    fn default_assets_exposes_bundled_icons() {
        let count = bundled_icon_count().unwrap_or(0);
        assert!(
            count > 0,
            "gpui-kit-assets should expose its default component icons"
        );
    }
}
