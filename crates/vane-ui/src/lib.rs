//! GPUI interface layer for Vane.
//!
//! Wraps `gpui-kit` and uses system fonts with bundled component icons from `gpui-kit-assets`.

pub mod l10n;
pub mod panel;
pub mod summon;
pub mod theme;
pub mod workbench;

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
    use gpui_kit::AssetSource;
    use gpui_kit::assets::IconName;
    use vane_core::actions::ActionId;
    use vane_core::query::Command;
    use vane_core::rank::Target;

    use super::{bundled_icon_count, default_assets, ui_version_banner};
    use crate::panel::{action_icon, command_icon};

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

        let assets = default_assets();
        let used_icons = [
            IconName::Search,
            IconName::Close,
            IconName::File,
            IconName::Folder,
            IconName::Frame,
            IconName::FileText,
            IconName::Play,
            IconName::Ellipsis,
            IconName::Settings,
            IconName::Palette,
            IconName::LayoutDashboard,
            IconName::TriangleAlert,
            IconName::CircleAlert,
            IconName::CircleCheck,
            IconName::Info,
            IconName::RotateCw,
            action_icon(ActionId::Open),
            action_icon(ActionId::Launch),
            action_icon(ActionId::SwitchWindow),
            action_icon(ActionId::RunCommand),
            action_icon(ActionId::RevealInFolder),
            action_icon(ActionId::CopyPath),
            action_icon(ActionId::CopyFile),
            action_icon(ActionId::CopyAnswer),
            command_icon(&Target::Command(Command::LockScreen)),
            command_icon(&Target::Command(Command::SystemSettings)),
            command_icon(&Target::Command(Command::CycleTheme)),
            command_icon(&Target::Command(Command::ToggleGlass)),
            command_icon(&Target::Command(Command::ToggleMotion)),
            command_icon(&Target::Command(Command::ReconnectIndex)),
            command_icon(&Target::Command(Command::RescanFiles)),
            command_icon(&Target::Command(Command::Quit)),
        ];
        for icon in used_icons {
            let path = icon.path();
            let loaded = assets
                .load(path.as_ref())
                .expect("asset load should not error");
            assert!(loaded.is_some(), "missing bundled icon asset: {path}");
        }
    }
}
