//! Layout and typography spacing tokens on a 4 px rhythm.

use gpui_kit::{Pixels, px};

/// Default launcher panel width.
pub const WIDTH: Pixels = px(760.0);
/// Default launcher panel height.
pub const HEIGHT: Pixels = px(520.0);
/// Threshold below which the panel switches to compact narrow layout.
pub const NARROW_THRESHOLD: Pixels = px(480.0);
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
