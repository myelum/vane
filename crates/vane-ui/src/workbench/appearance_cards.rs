//! Appearance, backdrop, reduced-motion, and recovery banner cards for the Vane Workbench.
//!
//! Also hosts the shared card shell, segmented choice button, toggle row, and callout
//! primitives reused across all Workbench settings cards.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Div, FontWeight, Role, SharedString, Stateful, TestSupportExt,
    Window, div, px,
};

use super::Workbench;
use super::model::{CorruptStoreNotice, backdrop_override_reason_key};
use crate::l10n;
use crate::theme::{BackdropPreference, Mode, Palette, ThemeChoice, VaneTheme, metrics};

/// Properties for a labelled on/off toggle row inside a settings card.
pub(super) struct ToggleRowProps {
    pub(super) id: &'static str,
    pub(super) label: String,
    pub(super) hint: String,
    pub(super) enabled: bool,
    pub(super) narrow: bool,
}

/// Render the top corrupt-settings recovery banner when `launch.toml` was preserved aside.
pub(super) fn render_corrupt_banner(
    notice: &CorruptStoreNotice,
    palette: &Palette,
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let detail = l10n::format(
        "workbench-corrupt-detail",
        &[("backup", &notice.backup_name), ("reason", &notice.reason)],
    );
    let recover_label = l10n::text("workbench-corrupt-recover");
    let hover = palette.hover;
    let aria = format!("{}: {detail}", l10n::text("workbench-corrupt-title"));

    let header = div()
        .flex()
        .items_start()
        .gap(px(10.0))
        .child(
            Icon::new(IconName::TriangleAlert)
                .size(px(16.0))
                .text_color(palette.danger),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(metrics::TEXT_BODY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.danger)
                        .child(l10n::text("workbench-corrupt-title")),
                )
                .child(
                    div()
                        .text_size(metrics::TEXT_SMALL)
                        .text_color(palette.text)
                        .child(detail),
                ),
        );

    let action = div()
        .id("workbench-recover-defaults")
        .role(Role::Button)
        .aria_label(SharedString::from(recover_label.clone()))
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .rounded(metrics::RADIUS_SM)
        .bg(palette.amber)
        .text_size(metrics::TEXT_SMALL)
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.on_amber)
        .cursor_pointer()
        .hover(move |s| s.opacity(0.92).border_color(hover))
        .on_click(cx.listener(|this, _, _, cx| this.recover_corrupt_store(cx)))
        .child(Icon::new(IconName::RotateCw).size(px(13.0)))
        .child(recover_label)
        .test_support();

    div()
        .id("workbench-corrupt-banner")
        .role(Role::Status)
        .aria_label(SharedString::from(aria))
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .rounded(metrics::RADIUS_MD)
        .bg(palette.danger_wash)
        .border_1()
        .border_color(palette.danger)
        .child(header)
        .child(div().flex().justify_end().child(action))
        .test_support()
        .into_any_element()
}

/// Render an inline error banner when a settings persistence save fails.
pub(super) fn render_persistence_error(detail: &str, palette: &Palette) -> AnyElement {
    let message = l10n::format("workbench-persist-error", &[("detail", detail)]);
    div()
        .id("workbench-persist-error")
        .role(Role::Status)
        .aria_label(SharedString::from(message.clone()))
        .px(px(12.0))
        .py(px(10.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(metrics::RADIUS_MD)
        .bg(palette.danger_wash)
        .border_1()
        .border_color(palette.danger)
        .text_size(metrics::TEXT_SMALL)
        .text_color(palette.danger)
        .child(
            Icon::new(IconName::CircleAlert)
                .size(px(14.0))
                .text_color(palette.danger),
        )
        .child(div().flex_1().min_w_0().child(message))
        .test_support()
        .into_any_element()
}

/// Render the Theme polarity and Reduced Motion settings card.
pub(super) fn render_theme_card(
    wb: &Workbench,
    narrow: bool,
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let active_theme = VaneTheme::get(cx);
    let palette = &active_theme.palette;
    let appearance = wb.state.appearance;

    let active_mode_text = match active_theme.mode {
        Mode::Light => l10n::text("workbench-theme-active-light"),
        Mode::Dark => l10n::text("workbench-theme-active-dark"),
    };

    let choices = [
        (ThemeChoice::System, "workbench-theme-system"),
        (ThemeChoice::Light, "workbench-theme-light"),
        (ThemeChoice::Dark, "workbench-theme-dark"),
    ];
    let buttons: Vec<AnyElement> = choices
        .into_iter()
        .map(|(choice, key)| {
            choice_button(key, &l10n::text(key), appearance.choice == choice, palette)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_theme(choice, window, cx);
                }))
                .test_support()
                .into_any_element()
        })
        .collect();

    let motion_hint = if appearance.accessibility.reduced_motion {
        l10n::text("workbench-reduce-motion-os-note")
    } else {
        l10n::text("workbench-reduce-motion-hint")
    };
    let motion_row = render_toggle_row(
        ToggleRowProps {
            id: "workbench-toggle-reduce-motion",
            label: l10n::text("workbench-reduce-motion-label"),
            hint: motion_hint,
            enabled: appearance.reduce_motion_active(),
            narrow,
        },
        palette,
        cx.listener(|this, _, window, cx| this.toggle_reduce_motion(window, cx)),
    );

    let high_contrast_note = appearance.accessibility.high_contrast.then(|| {
        info_callout(
            "workbench-high-contrast-note",
            &l10n::text("workbench-high-contrast-note"),
            palette,
        )
    });

    card_shell(
        "workbench-card-theme",
        &l10n::text("workbench-card-theme-title"),
        &l10n::text("workbench-card-theme-desc"),
        palette,
    )
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .children(buttons),
    )
    .child(
        div()
            .id("workbench-theme-active-mode")
            .role(Role::Status)
            .aria_label(SharedString::from(active_mode_text.clone()))
            .text_size(metrics::TEXT_TINY)
            .text_color(palette.muted)
            .child(active_mode_text)
            .test_support(),
    )
    .children(high_contrast_note)
    .child(
        div()
            .pt(px(8.0))
            .border_t_1()
            .border_color(palette.hairline)
            .child(motion_row),
    )
    .test_support()
    .into_any_element()
}

/// Render the Window Backdrop material card with OS accessibility fallback explanation.
pub(super) fn render_backdrop_card(wb: &Workbench, cx: &mut Context<Workbench>) -> AnyElement {
    let palette = VaneTheme::get(cx).palette;
    let appearance = wb.state.appearance;

    let options = [
        (BackdropPreference::Acrylic, "workbench-backdrop-acrylic"),
        (BackdropPreference::Mica, "workbench-backdrop-mica"),
        (BackdropPreference::MicaAlt, "workbench-backdrop-mica-alt"),
        (BackdropPreference::Opaque, "workbench-backdrop-opaque"),
    ];
    let buttons: Vec<AnyElement> = options
        .into_iter()
        .map(|(backdrop, key)| {
            choice_button(
                key,
                &l10n::text(key),
                appearance.backdrop == backdrop,
                &palette,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_backdrop(backdrop, window, cx);
            }))
            .test_support()
            .into_any_element()
        })
        .collect();

    let override_note = backdrop_override_reason_key(appearance.accessibility).map(|key| {
        info_callout(
            "workbench-backdrop-override-note",
            &l10n::text(key),
            &palette,
        )
    });

    card_shell(
        "workbench-card-backdrop",
        &l10n::text("workbench-card-backdrop-title"),
        &l10n::text("workbench-card-backdrop-desc"),
        &palette,
    )
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .children(buttons),
    )
    .children(override_note)
    .test_support()
    .into_any_element()
}

/// Shared rounded settings card container with title and subtitle.
pub(super) fn card_shell(
    id: &'static str,
    title: &str,
    desc: &str,
    palette: &Palette,
) -> Stateful<Div> {
    div()
        .id(id)
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .rounded(metrics::RADIUS_MD)
        .bg(palette.raised)
        .border_1()
        .border_color(palette.hairline)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(metrics::TEXT_BODY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .text_size(metrics::TEXT_SMALL)
                        .text_color(palette.muted)
                        .child(desc.to_owned()),
                ),
        )
}

/// Shared segmented option button meeting WCAG 3.0:1 control contrast.
pub(super) fn choice_button(
    id: &'static str,
    label: &str,
    selected: bool,
    palette: &Palette,
) -> Stateful<Div> {
    let hover = palette.hover;
    div()
        .id(id)
        .role(Role::Button)
        .aria_selected(selected)
        .aria_label(SharedString::from(label.to_owned()))
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(metrics::RADIUS_SM)
        .border_1()
        .cursor_pointer()
        .text_size(metrics::TEXT_SMALL)
        .map(|btn| {
            if selected {
                btn.bg(palette.amber_wash)
                    .border_color(palette.amber)
                    .text_color(palette.text)
                    .font_weight(FontWeight::SEMIBOLD)
            } else {
                btn.bg(palette.well)
                    .border_color(palette.control_border)
                    .text_color(palette.text)
                    .hover(move |s| s.bg(hover))
            }
        })
        .child(label.to_owned())
}

/// Shared informational amber callout banner.
pub(super) fn info_callout(id: &'static str, text: &str, palette: &Palette) -> AnyElement {
    div()
        .id(id)
        .role(Role::Status)
        .aria_label(SharedString::from(text.to_owned()))
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(metrics::RADIUS_SM)
        .bg(palette.amber_wash)
        .border_1()
        .border_color(palette.amber)
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.text)
        .child(
            Icon::new(IconName::Info)
                .size(px(13.0))
                .text_color(palette.amber),
        )
        .child(div().flex_1().min_w_0().child(text.to_owned()))
        .test_support()
        .into_any_element()
}

/// Shared labelled on/off toggle row with high-contrast pill indicator.
pub(super) fn render_toggle_row(
    props: ToggleRowProps,
    palette: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let state_label = if props.enabled {
        l10n::text("workbench-state-on")
    } else {
        l10n::text("workbench-state-off")
    };
    let hover = palette.hover;

    let text_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(props.label.clone()),
        )
        .children((!props.narrow).then(|| {
            div()
                .text_size(metrics::TEXT_TINY)
                .text_color(palette.muted)
                .child(props.hint)
        }));

    let pill = div()
        .flex_none()
        .h(px(24.0))
        .min_w(px(44.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .map(|el| {
            if props.enabled {
                el.bg(palette.amber)
                    .border_color(palette.amber)
                    .text_color(palette.on_amber)
            } else {
                el.bg(palette.well)
                    .border_color(palette.control_border)
                    .text_color(palette.text)
            }
        })
        .text_size(metrics::TEXT_TINY)
        .font_weight(FontWeight::SEMIBOLD)
        .child(state_label.clone());

    div()
        .id(props.id)
        .role(Role::Button)
        .aria_selected(props.enabled)
        .aria_label(SharedString::from(format!(
            "{}: {state_label}",
            props.label
        )))
        .py(px(4.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .rounded(metrics::RADIUS_SM)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(on_click)
        .child(text_col)
        .child(pill)
        .test_support()
        .into_any_element()
}
