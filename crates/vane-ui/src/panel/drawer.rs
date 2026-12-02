//! GPUI renderer for Vane's typed action drawer overlay and footer toggle button.
//!
//! Renders elevated drawer menus anchored above the footer using semantic theme tokens,
//! bundled `gpui-kit-assets` icons, Fluent `.ftl` copy, and reduced-motion-aware settle.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, BoxShadow, Context, FontWeight, Role, SharedString, TestSupportExt, div, point, px,
};
use vane_core::actions::{ActionId, ActionSpec};
use vane_core::rank::Slot;

use super::Panel;
use crate::l10n;
use crate::theme::{Palette, VaneTheme, metrics, motion};

#[derive(Clone, Copy)]
struct DrawerRowProps {
    position: usize,
    spec: ActionSpec,
    active: bool,
}

impl Panel {
    pub(super) fn render_drawer_overlay(
        &self,
        narrow: bool,
        reduce_motion: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let drawer = self.drawer.as_ref()?;
        let palette = VaneTheme::get(cx).palette;
        let title = match self.results.slot(self.selected_slot) {
            Some(Slot::Item(item)) => item.title.clone(),
            Some(Slot::Answer(answer)) => answer.result.clone(),
            None => return None,
        };
        let rows: Vec<AnyElement> = drawer
            .actions
            .iter()
            .enumerate()
            .map(|(position, &spec)| {
                let props = DrawerRowProps {
                    position,
                    spec,
                    active: position == drawer.selected,
                };
                render_drawer_row(props, &palette, cx)
            })
            .collect();

        let card = div()
            .id("action-drawer")
            .role(Role::Menu)
            .aria_label(SharedString::from(l10n::text("drawer-title")))
            .occlude()
            .map(|el| {
                if narrow {
                    el.w_full()
                } else {
                    el.w(metrics::DRAWER_WIDTH)
                }
            })
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(metrics::RADIUS_MD)
            .bg(palette.raised)
            .border_1()
            .border_color(palette.hairline)
            .shadow(drawer_elevation(&palette))
            .child(render_drawer_heading(title, &palette))
            .children(rows)
            .test_support();

        let backdrop = div()
            .id("drawer-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_click(cx.listener(|this, _, window, cx| this.close_drawer(window, cx)))
            .test_support();

        let anchor = div()
            .absolute()
            .right(px(8.0))
            .bottom(metrics::FOOTER + px(8.0))
            .map(|el| if narrow { el.left(px(8.0)) } else { el })
            .child(motion::settle(card, "action-drawer-card", reduce_motion));

        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .child(backdrop)
                .child(anchor)
                .into_any_element(),
        )
    }
}

/// Render the clickable footer button that opens or closes the action drawer.
pub(super) fn render_actions_toggle(
    open: bool,
    narrow: bool,
    palette: &Palette,
    cx: &mut Context<Panel>,
) -> impl IntoElement + use<> {
    let hover = palette.hover;
    div()
        .id("actions-toggle")
        .role(Role::Button)
        .aria_selected(open)
        .aria_label(SharedString::from(l10n::text("drawer-toggle-aria")))
        .flex_none()
        .h(px(22.0))
        .px(px(7.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .rounded(metrics::RADIUS_SM)
        .border_1()
        .border_color(if open {
            palette.amber_line
        } else {
            palette.hairline
        })
        .bg(if open {
            palette.amber_wash
        } else {
            palette.well
        })
        .text_size(metrics::TEXT_TINY)
        .text_color(if open { palette.text } else { palette.muted })
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_drawer(window, cx);
        }))
        .child(
            Icon::new(IconName::Ellipsis)
                .size(px(12.0))
                .text_color(if open { palette.amber } else { palette.muted }),
        )
        .children((!narrow).then(|| l10n::text("key-tab")))
        .child(l10n::text("hint-actions"))
        .test_support()
}

fn render_drawer_heading(title: String, palette: &Palette) -> AnyElement {
    div()
        .px(px(8.0))
        .py(px(4.0))
        .truncate()
        .text_size(metrics::TEXT_TINY)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.muted)
        .child(title)
        .into_any_element()
}

fn render_drawer_row(
    props: DrawerRowProps,
    palette: &Palette,
    cx: &mut Context<Panel>,
) -> AnyElement {
    let DrawerRowProps {
        position,
        spec,
        active,
    } = props;
    let hover = palette.hover;
    let label = l10n::text(spec.l10n_key);
    let shortcut = spec.shortcut_l10n_key.map(l10n::text);

    div()
        .id(("drawer-action", position))
        .role(Role::MenuItem)
        .aria_selected(active)
        .aria_label(SharedString::from(label.clone()))
        .h(metrics::DRAWER_ROW)
        .px(px(8.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(metrics::RADIUS_SM)
        .border_1()
        .cursor_pointer()
        .map(|row| {
            if active {
                row.bg(palette.selected).border_color(palette.amber_line)
            } else {
                row.border_color(palette.clear)
                    .hover(move |style| style.bg(hover))
            }
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            let _ = this.invoke_drawer_action(position, window, cx);
        }))
        .child(
            Icon::new(action_icon(spec.id))
                .size(px(14.0))
                .text_color(if active { palette.amber } else { palette.muted }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_SMALL)
                .text_color(palette.text)
                .child(label),
        )
        .children(shortcut.map(|key| render_drawer_kbd(key, palette)))
        .test_support()
        .into_any_element()
}

fn render_drawer_kbd(key: String, palette: &Palette) -> AnyElement {
    div()
        .flex_none()
        .h(px(18.0))
        .min_w(px(18.0))
        .px(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .border_1()
        .border_color(palette.hairline)
        .bg(palette.well)
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.muted)
        .child(key)
        .into_any_element()
}

fn drawer_elevation(palette: &Palette) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: palette.shadow,
        offset: point(px(0.0), px(8.0)),
        blur_radius: px(20.0),
        spread_radius: px(0.0),
        inset: false,
    }]
}

/// Resolve the bundled `gpui-kit-assets` icon for one typed [`ActionId`].
pub(crate) const fn action_icon(action: ActionId) -> IconName {
    match action {
        ActionId::Open | ActionId::Launch => IconName::ExternalLink,
        ActionId::SwitchWindow => IconName::Frame,
        ActionId::RunCommand => IconName::Play,
        ActionId::RevealInFolder => IconName::FolderOpen,
        ActionId::CopyFile => IconName::File,
        ActionId::CopyAnswer
        | ActionId::CopyEquation
        | ActionId::CopyPath
        | ActionId::CopyLine
        | ActionId::CopyTitle => IconName::Copy,
    }
}
