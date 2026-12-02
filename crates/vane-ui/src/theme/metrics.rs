//! Layout and typography spacing tokens on a 4 px rhythm.

use gpui_kit::{Pixels, px};

/// Default launcher panel width.
pub const WIDTH: Pixels = px(760.0);
/// Default launcher panel height.
pub const HEIGHT: Pixels = px(520.0);
/// Default Settings Workbench window width.
pub const WORKBENCH_WIDTH: Pixels = px(780.0);
/// Default Settings Workbench window height.
pub const WORKBENCH_HEIGHT: Pixels = px(600.0);
/// Width of the desktop Workbench navigation rail.
pub const WORKBENCH_RAIL_WIDTH: Pixels = px(180.0);
/// Height of the custom Workbench titlebar.
pub const TITLEBAR_HEIGHT: Pixels = px(36.0);
/// Width of each Workbench titlebar window-control button (the Windows 11 caption-button width).
pub const TITLEBAR_CONTROL_WIDTH: Pixels = px(46.0);
/// Threshold below which the Workbench switches from left rail to compact top tabs.
pub const WORKBENCH_NARROW_THRESHOLD: Pixels = px(560.0);
/// Threshold below which the panel switches to compact narrow layout.
pub const NARROW_THRESHOLD: Pixels = px(480.0);
/// Threshold below which Precision Split collapses the preview pane behind a toggle.
pub const SPLIT_THRESHOLD: Pixels = px(640.0);
/// Width fraction allocated to the left result list in 58:42 Precision Split.
pub const SPLIT_LIST_RATIO: f32 = 0.58;
/// Search header height.
pub const HEADER: Pixels = px(56.0);
/// Scope strip height.
pub const SCOPES: Pixels = px(36.0);
/// Footer status bar height.
pub const FOOTER: Pixels = px(36.0);
/// Standard result row height.
pub const ROW: Pixels = px(44.0);
/// Section heading height.
pub const SECTION: Pixels = px(28.0);
/// Instant answer card height.
pub const ANSWER: Pixels = px(104.0);
/// Horizontal/vertical list inset padding.
pub const LIST_PADDING: Pixels = px(6.0);
/// Row icon tile square size.
pub const ICON_TILE: Pixels = px(28.0);
/// Preview title icon tile square size.
pub const PREVIEW_ICON_TILE: Pixels = px(32.0);
/// Action drawer overlay width on desktop layouts.
pub const DRAWER_WIDTH: Pixels = px(256.0);
/// Standard action drawer row height.
pub const DRAWER_ROW: Pixels = px(32.0);
/// Overdraw buffer for the virtualized result list.
pub const LIST_OVERDRAW: Pixels = px(240.0);

/// Outer window corner radius (8 px on Windows to match DWM rounding).
pub const RADIUS: Pixels = if cfg!(windows) { px(8.0) } else { px(12.0) };
/// Medium card corner radius.
pub const RADIUS_MD: Pixels = px(8.0);
/// Compact control and row corner radius.
pub const RADIUS_SM: Pixels = px(6.0);

/// Search field font size.
pub const TEXT_INPUT: Pixels = px(17.0);
/// Primary body font size.
pub const TEXT_BODY: Pixels = px(13.5);
/// Secondary subtitle and tab font size.
pub const TEXT_SMALL: Pixels = px(12.0);
/// Metadata badge, count, and keycap font size.
pub const TEXT_TINY: Pixels = px(11.0);
/// Prominent instant answer result font size.
pub const TEXT_RESULT: Pixels = px(28.0);
