//! Hotkey rebinding, search provider toggle, and live index status cards for Vane Workbench.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, Role, SharedString, TestSupportExt, div, px,
};

use super::Workbench;
use super::appearance_cards::{ToggleRowProps, card_shell, choice_button, render_toggle_row};
use super::model::{HOTKEY_PRESETS, HotkeyRebindFeedback, ProviderKind, WorkbenchIndexStatus};
use crate::l10n;
use crate::theme::{Palette, VaneTheme, metrics};

/// Render the Global Shortcut card with presets, custom chord input, and inline rebind status.
pub(super) fn render_hotkey_card(
    wb: &Workbench,
    narrow: bool,
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let palette = VaneTheme::get(cx).palette;
    let active = wb.state.active_hotkey.as_deref();
    let presets: Vec<AnyElement> = HOTKEY_PRESETS
        .iter()
        .enumerate()
        .map(|(ix, &chord)| {
            let id = match ix {
                0 => "workbench-hotkey-preset-0",
                1 => "workbench-hotkey-preset-1",
                _ => "workbench-hotkey-preset-2",
            };
            let selected = active.is_some_and(|current| current.eq_ignore_ascii_case(chord));
            choice_button(id, chord, selected, &palette)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.request_rebind(chord.to_owned(), cx);
                }))
                .test_support()
                .into_any_element()
        })
        .collect();

    let current_row = render_active_hotkey_row(active, &palette);
    let custom_row = render_custom_hotkey_row(wb, narrow, &palette, cx);
    let feedback = render_hotkey_feedback(&wb.state.hotkey_feedback, &palette);

    card_shell(
        "workbench-card-hotkey",
        &l10n::text("workbench-card-hotkey-title"),
        &l10n::text("workbench-card-hotkey-desc"),
        &palette,
    )
    .child(current_row)
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .children(presets),
    )
    .child(custom_row)
    .children(feedback)
    .test_support()
    .into_any_element()
}

fn render_active_hotkey_row(active: Option<&str>, palette: &Palette) -> AnyElement {
    let (badge_label, badge_bg, badge_border, badge_text) = match active {
        Some(chord) => (
            chord.to_owned(),
            palette.amber_wash,
            palette.amber,
            palette.text,
        ),
        None => (
            l10n::text("workbench-hotkey-unavailable"),
            palette.danger_wash,
            palette.danger,
            palette.danger,
        ),
    };

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(metrics::TEXT_SMALL)
                .text_color(palette.muted)
                .child(l10n::text("workbench-hotkey-current")),
        )
        .child(
            div()
                .id("workbench-active-hotkey")
                .role(Role::Status)
                .aria_label(SharedString::from(badge_label.clone()))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(metrics::RADIUS_SM)
                .bg(badge_bg)
                .border_1()
                .border_color(badge_border)
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(badge_text)
                .child(badge_label)
                .test_support(),
        )
        .into_any_element()
}

fn render_custom_hotkey_row(
    wb: &Workbench,
    narrow: bool,
    palette: &Palette,
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let custom_input = Input::new(&wb.hotkey_input)
        .appearance(false)
        .bordered(false)
        .focus_bordered(false)
        .text_size(metrics::TEXT_SMALL);
    let apply_label = l10n::text("workbench-hotkey-apply");

    div()
        .flex()
        .map(|row| {
            if narrow {
                row.flex_col()
            } else {
                row.flex_row().items_center()
            }
        })
        .gap(px(8.0))
        .child(
            div()
                .id("workbench-hotkey-input")
                .flex_1()
                .min_w_0()
                .h(px(32.0))
                .px(px(10.0))
                .flex()
                .items_center()
                .rounded(metrics::RADIUS_SM)
                .bg(palette.well)
                .border_1()
                .border_color(palette.control_border)
                .child(div().flex_1().min_w_0().child(custom_input))
                .test_support(),
        )
        .child(
            div()
                .id("workbench-hotkey-apply")
                .role(Role::Button)
                .aria_label(SharedString::from(apply_label.clone()))
                .h(px(32.0))
                .px(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(metrics::RADIUS_SM)
                .bg(palette.amber)
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.on_amber)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.submit_custom_hotkey(cx)))
                .child(apply_label)
                .test_support(),
        )
        .into_any_element()
}

/// Render the Search Providers toggle card persisted via `launch.toml`.
pub(super) fn render_providers_card(
    wb: &Workbench,
    narrow: bool,
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let palette = VaneTheme::get(cx).palette;
    let toggles = wb.state.providers;

    let rows: Vec<AnyElement> = ProviderKind::ALL
        .into_iter()
        .enumerate()
        .map(|(ix, provider)| {
            let mut row = div().child(render_toggle_row(
                ToggleRowProps {
                    id: provider.id(),
                    label: l10n::text(provider.label_key()),
                    hint: l10n::text(provider.hint_key()),
                    enabled: toggles.is_enabled(provider),
                    narrow,
                },
                &palette,
                cx.listener(move |this, _, _, cx| this.toggle_provider(provider, cx)),
            ));
            if ix > 0 {
                row = row.pt(px(8.0)).border_t_1().border_color(palette.hairline);
            }
            row.into_any_element()
        })
        .collect();

    card_shell(
        "workbench-card-providers",
        &l10n::text("workbench-card-providers-title"),
        &l10n::text("workbench-card-providers-desc"),
        &palette,
    )
    .child(div().flex().flex_col().gap(px(8.0)).children(rows))
    .test_support()
    .into_any_element()
}

/// Render the live Index Status card covering Online, Busy, Degraded, Offline, and ACCESS_DENIED.
pub(super) fn render_index_card(wb: &Workbench, cx: &mut Context<Workbench>) -> AnyElement {
    let palette = VaneTheme::get(cx).palette;
    let (badge_text, detail_text, dot_color) =
        format_index_status(&wb.state.index_status, &palette);
    let refresh_label = l10n::text("workbench-index-refresh");
    let hover = palette.hover;

    let badge = div()
        .id("workbench-index-status-badge")
        .role(Role::Status)
        .aria_label(SharedString::from(badge_text.clone()))
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(metrics::RADIUS_SM)
        .bg(palette.well)
        .border_1()
        .border_color(palette.control_border)
        .child(div().flex_none().size(px(8.0)).rounded_full().bg(dot_color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(badge_text),
        )
        .test_support();

    let refresh_btn = div()
        .id("workbench-index-refresh")
        .role(Role::Button)
        .aria_label(SharedString::from(refresh_label.clone()))
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .rounded(metrics::RADIUS_SM)
        .bg(palette.well)
        .border_1()
        .border_color(palette.control_border)
        .text_size(metrics::TEXT_SMALL)
        .text_color(palette.text)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(cx.listener(|this, _, _, cx| this.refresh_index_status(cx)))
        .child(
            Icon::new(IconName::RefreshCw)
                .size(px(13.0))
                .text_color(palette.muted),
        )
        .child(refresh_label)
        .test_support();

    card_shell(
        "workbench-card-index",
        &l10n::text("workbench-card-index-title"),
        &l10n::text("workbench-card-index-desc"),
        &palette,
    )
    .child(badge)
    .children(detail_text.map(|detail| {
        div()
            .text_size(metrics::TEXT_TINY)
            .text_color(palette.muted)
            .child(detail)
    }))
    .child(div().flex().justify_start().child(refresh_btn))
    .test_support()
    .into_any_element()
}

fn render_hotkey_feedback(
    feedback: &HotkeyRebindFeedback,
    palette: &Palette,
) -> Option<AnyElement> {
    match feedback {
        HotkeyRebindFeedback::Idle => None,
        HotkeyRebindFeedback::Saved { active } => {
            let msg = l10n::format("workbench-hotkey-saved", &[("active", active)]);
            Some(feedback_box(
                msg,
                palette.well,
                palette.success,
                palette.text,
                IconName::CircleCheck,
                palette.success,
            ))
        }
        HotkeyRebindFeedback::Failed {
            attempted,
            kept,
            detail,
        } => {
            let msg = match kept {
                Some(active_chord) => l10n::format(
                    "workbench-hotkey-failed",
                    &[
                        ("attempted", attempted),
                        ("kept", active_chord),
                        ("detail", detail),
                    ],
                ),
                None => l10n::format(
                    "workbench-hotkey-failed-none",
                    &[("attempted", attempted), ("detail", detail)],
                ),
            };
            Some(feedback_box(
                msg,
                palette.danger_wash,
                palette.danger,
                palette.danger,
                IconName::TriangleAlert,
                palette.danger,
            ))
        }
    }
}

fn feedback_box(
    msg: String,
    bg: Hsla,
    border: Hsla,
    text_color: Hsla,
    icon: IconName,
    icon_color: Hsla,
) -> AnyElement {
    div()
        .id("workbench-hotkey-feedback")
        .role(Role::Status)
        .aria_label(SharedString::from(msg.clone()))
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(metrics::RADIUS_SM)
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(metrics::TEXT_TINY)
        .font_weight(FontWeight::MEDIUM)
        .text_color(text_color)
        .child(Icon::new(icon).size(px(13.0)).text_color(icon_color))
        .child(div().flex_1().min_w_0().child(msg))
        .test_support()
        .into_any_element()
}

fn format_index_status(
    status: &WorkbenchIndexStatus,
    palette: &Palette,
) -> (String, Option<String>, Hsla) {
    match status {
        WorkbenchIndexStatus::Checking => {
            (l10n::text("workbench-index-checking"), None, palette.muted)
        }
        WorkbenchIndexStatus::Online {
            files,
            building,
            unknown_revision,
        } => {
            let files_str = files.to_string();
            let badge = match building {
                Some(pct) => l10n::format(
                    "workbench-index-building",
                    &[("files", &files_str), ("percent", &pct.to_string())],
                ),
                None => l10n::format("workbench-index-online", &[("files", &files_str)]),
            };
            let detail = unknown_revision.then(|| l10n::text("workbench-index-unknown-revision"));
            (badge, detail, palette.success)
        }
        WorkbenchIndexStatus::BusyTemporary => (
            l10n::text("workbench-index-busy"),
            Some(l10n::text("workbench-index-busy-detail")),
            palette.amber,
        ),
        WorkbenchIndexStatus::Degraded {
            roots,
            degraded_volumes,
        } => (
            l10n::format(
                "workbench-index-degraded",
                &[("volumes", &degraded_volumes.to_string())],
            ),
            Some(l10n::format(
                "workbench-index-local-roots",
                &[("roots", &roots.to_string())],
            )),
            palette.warning,
        ),
        WorkbenchIndexStatus::Offline { roots } => (
            l10n::text("workbench-index-offline"),
            Some(l10n::format(
                "workbench-index-local-roots",
                &[("roots", &roots.to_string())],
            )),
            palette.warning,
        ),
        WorkbenchIndexStatus::AccountUnavailable { roots } => (
            l10n::text("workbench-index-account-unavailable"),
            Some(l10n::format(
                "workbench-index-local-roots",
                &[("roots", &roots.to_string())],
            )),
            palette.danger,
        ),
    }
}
