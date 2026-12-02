//! Custom Settings Workbench titlebar that replaces the native Windows caption.
//!
//! Draws the Vane brand mark, the localized window title, and Minimize / Maximize-Restore /
//! Close controls from theme tokens. On Windows the drag strip and the three buttons register as
//! native [`WindowControlArea`] hit regions, so Snap Layouts, caption double-click and the system
//! menu keep working. Elsewhere the same elements drive the window through event handlers.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Div, FontWeight, Hsla, MouseButton, MouseDownEvent, Role, SharedString,
    Stateful, TestSupportExt, Window, WindowControlArea, div, px,
};

use crate::l10n;
use crate::theme::{Palette, metrics};

/// Element id of the whole titlebar strip.
pub(super) const TITLEBAR_ID: &str = "workbench-titlebar";
/// Element id of the draggable brand-and-title region.
pub(super) const DRAG_ID: &str = "workbench-titlebar-drag";
/// Element id of the localized window title text.
pub(super) const TITLE_ID: &str = "workbench-titlebar-title";

/// Side length of the amber brand tile.
const BRAND_TILE: f32 = 20.0;
/// Size of every window-control glyph.
const GLYPH: f32 = 12.0;

/// One window-control button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Fill and ink for one interaction state of a control.
#[derive(Debug, Clone, Copy)]
pub(super) struct ControlColors {
    pub(super) fill: Hsla,
    pub(super) ink: Hsla,
}

impl Control {
    /// The middle button toggles between Maximize and Restore with the window state.
    pub(super) const fn for_maximized(maximized: bool) -> Self {
        if maximized {
            Self::Restore
        } else {
            Self::Maximize
        }
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Minimize => "workbench-titlebar-min",
            Self::Maximize => "workbench-titlebar-max",
            Self::Restore => "workbench-titlebar-restore",
            Self::Close => "workbench-titlebar-close",
        }
    }

    /// Native hit-test region Windows maps to the matching caption button.
    pub(super) const fn area(self) -> WindowControlArea {
        match self {
            Self::Minimize => WindowControlArea::Min,
            Self::Maximize | Self::Restore => WindowControlArea::Max,
            Self::Close => WindowControlArea::Close,
        }
    }

    pub(super) const fn label_key(self) -> &'static str {
        match self {
            Self::Minimize => "workbench-titlebar-minimize",
            Self::Maximize => "workbench-titlebar-maximize",
            Self::Restore => "workbench-titlebar-restore",
            Self::Close => "workbench-titlebar-close",
        }
    }

    const fn icon(self) -> IconName {
        match self {
            Self::Minimize => IconName::WindowMinimize,
            Self::Maximize => IconName::WindowMaximize,
            Self::Restore => IconName::WindowRestore,
            Self::Close => IconName::WindowClose,
        }
    }

    /// Hover colors: a neutral wash for Minimize/Maximize, solid danger for Close.
    pub(super) fn hover_colors(self, palette: &Palette) -> ControlColors {
        match self {
            Self::Close => ControlColors {
                fill: palette.danger,
                ink: palette.on_danger,
            },
            _ => ControlColors {
                fill: palette.hover,
                ink: palette.text,
            },
        }
    }

    /// Pressed colors: a deeper neutral wash, or the danger fill plus an inset ring for Close.
    pub(super) fn pressed_colors(self, palette: &Palette) -> ControlColors {
        match self {
            Self::Close => ControlColors {
                fill: palette.danger,
                ink: palette.on_danger,
            },
            _ => ControlColors {
                fill: palette.selected,
                ink: palette.text,
            },
        }
    }

    /// Run this control against `window` on platforms without native caption hit-testing.
    fn perform(self, window: &mut Window) {
        match self {
            Self::Minimize => window.minimize_window(),
            Self::Maximize | Self::Restore => window.zoom_window(),
            Self::Close => window.remove_window(),
        }
    }
}

/// Render the full-width titlebar strip for the current window state.
pub(super) fn render_titlebar(palette: &Palette, window: &Window) -> AnyElement {
    let maximized = window.is_maximized();
    div()
        .id(TITLEBAR_ID)
        .flex_none()
        .h(metrics::TITLEBAR_HEIGHT)
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .map(|bar| {
            if maximized {
                bar
            } else {
                bar.rounded_t(metrics::RADIUS)
            }
        })
        .bg(palette.chrome)
        .border_b_1()
        .border_color(palette.hairline)
        .child(render_drag_region(palette))
        .child(render_controls(palette, maximized))
        .test_support()
        .into_any_element()
}

fn render_drag_region(palette: &Palette) -> AnyElement {
    div()
        .id(DRAG_ID)
        .flex_1()
        .min_w_0()
        .h_full()
        .pl(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .map(drag_behavior)
        .child(render_brand_mark(palette))
        .child(
            div()
                .id(TITLE_ID)
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(l10n::text("workbench-title"))
                .test_support(),
        )
        .test_support()
        .into_any_element()
}

/// Windows maps the strip to the native caption; elsewhere a press moves or zooms the window.
fn drag_behavior(region: Stateful<Div>) -> Stateful<Div> {
    if cfg!(windows) {
        region.window_control_area(WindowControlArea::Drag)
    } else {
        region.on_mouse_down(MouseButton::Left, press_drag_region)
    }
}

fn press_drag_region(event: &MouseDownEvent, window: &mut Window, _: &mut App) {
    if event.click_count >= 2 {
        window.zoom_window();
    } else {
        window.start_window_move();
    }
}

/// Amber tile with a chevron: the in-app counterpart of the `vane.ico` emblem.
fn render_brand_mark(palette: &Palette) -> AnyElement {
    div()
        .flex_none()
        .size(px(BRAND_TILE))
        .flex()
        .items_center()
        .justify_center()
        .rounded(metrics::RADIUS_SM)
        .bg(palette.amber)
        .text_color(palette.on_amber)
        .child(Icon::new(IconName::ChevronRight).size(px(GLYPH)))
        .into_any_element()
}

fn render_controls(palette: &Palette, maximized: bool) -> AnyElement {
    div()
        .flex_none()
        .h_full()
        .flex()
        .flex_row()
        .children(
            [
                Control::Minimize,
                Control::for_maximized(maximized),
                Control::Close,
            ]
            .map(|control| render_control(control, palette)),
        )
        .into_any_element()
}

fn render_control(control: Control, palette: &Palette) -> AnyElement {
    let hover = control.hover_colors(palette);
    let pressed = control.pressed_colors(palette);
    let ring = Hsla {
        a: 0.6,
        ..pressed.ink
    };
    let label = SharedString::from(l10n::text(control.label_key()));
    div()
        .id(control.id())
        .role(Role::Button)
        .aria_label(label)
        .w(metrics::TITLEBAR_CONTROL_WIDTH)
        .h_full()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(palette.clear)
        .text_color(palette.text)
        .cursor_pointer()
        .hover(move |style| style.bg(hover.fill).text_color(hover.ink))
        .active(move |style| {
            let style = style.bg(pressed.fill).text_color(pressed.ink);
            if control == Control::Close {
                style.border_color(ring)
            } else {
                style
            }
        })
        .map(|button| {
            if cfg!(windows) {
                button.window_control_area(control.area())
            } else {
                button.on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    control.perform(window);
                })
            }
        })
        .child(Icon::new(control.icon()).size(px(GLYPH)))
        .test_support()
        .into_any_element()
}
