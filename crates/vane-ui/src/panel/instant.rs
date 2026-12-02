//! Instant answer card for calculator and unit-conversion results.
//!
//! Renders `vane_core::instant::Answer` with tabular numerals, localized labels,
//! system monospace expression typography, and explicit superseded styling.

use std::sync::Arc;

use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, Entity, FontFeatures, FontWeight, Role, SharedString,
    TestSupportExt, div, px,
};
use vane_core::instant::{AlternateKind, Answer, AnswerKind};
use vane_core::query::Revision;

use super::Panel;
use crate::l10n;
use crate::theme::{Palette, metrics};

/// Display state for the rendered instant answer card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AnswerCardState {
    pub revision: Revision,
    pub selected: bool,
    pub superseded: bool,
}

/// Rendered instant answer snapshot verified on click/double-click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AnswerClickTarget {
    pub revision: Revision,
    pub input: String,
    pub result: String,
}

/// Render the instant answer row/card at slot 0 of the result list.
pub(super) fn render_answer_card(
    entity: Entity<Panel>,
    answer: &Answer,
    state: AnswerCardState,
    palette: &Palette,
    cx: &App,
) -> AnyElement {
    let AnswerCardState {
        revision,
        selected,
        superseded,
    } = state;
    let mono_font = KitTheme::global(cx).mono_font_family.clone();
    let spoken = format!("{} = {}", answer.input, answer.result);
    let click_target = AnswerClickTarget {
        revision,
        input: answer.input.clone(),
        result: answer.result.clone(),
    };
    let hover = palette.hover;
    let hint = if superseded {
        l10n::text("answer-superseded-hint")
    } else {
        l10n::text("answer-copy-hint")
    };

    div()
        .id("answer")
        .role(Role::ListBoxOption)
        .aria_selected(selected)
        .aria_label(SharedString::from(spoken))
        .relative()
        .h(metrics::ANSWER)
        .mx(metrics::LIST_PADDING)
        .px(px(12.0))
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.0))
        .min_w_0()
        .overflow_hidden()
        .rounded(metrics::RADIUS_SM)
        .border_1()
        .map(|card| style_answer_surface(card, selected, superseded, palette, hover))
        .when(superseded, |card| card.opacity(0.55))
        .cursor_pointer()
        .on_click(move |event: &ClickEvent, window, cx| {
            let target = click_target.clone();
            entity.update(cx, |panel, cx| {
                let _ = panel.handle_answer_click(&target, event.click_count(), window, cx);
            });
        })
        .children(selected.then(|| answer_accent_bar(superseded, palette)))
        .child(answer_top_row(answer.kind, hint, palette))
        .child(answer_expression_line(&answer.input, mono_font, palette))
        .child(answer_value_line(&answer.result, palette))
        .child(answer_alternates_row(answer, palette))
        .test_support()
        .into_any_element()
}

fn style_answer_surface(
    card: gpui_kit::Stateful<Div>,
    selected: bool,
    superseded: bool,
    palette: &Palette,
    hover: gpui_kit::Hsla,
) -> gpui_kit::Stateful<Div> {
    if selected {
        card.bg(palette.selected).border_color(if superseded {
            palette.hairline
        } else {
            palette.amber_line
        })
    } else {
        card.bg(palette.pane)
            .border_color(palette.hairline)
            .hover(move |style| style.bg(hover))
    }
}

fn answer_accent_bar(superseded: bool, palette: &Palette) -> Div {
    div()
        .absolute()
        .left_0()
        .top(px(12.0))
        .bottom(px(12.0))
        .w(px(3.0))
        .rounded_full()
        .bg(if superseded {
            palette.muted
        } else {
            palette.amber
        })
}

fn answer_expression_line(input: &str, mono_font: SharedString, palette: &Palette) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(metrics::TEXT_SMALL)
        .text_color(palette.muted)
        .font_family(mono_font)
        .child(input.to_owned())
}

fn answer_value_line(result: &str, palette: &Palette) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(metrics::TEXT_RESULT)
        .line_height(px(34.0))
        .font_weight(FontWeight::SEMIBOLD)
        .font_features(tabular_numerals())
        .text_color(palette.text)
        .child(result.to_owned())
}

fn answer_top_row(kind: AnswerKind, hint: String, palette: &Palette) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .min_w_0()
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.muted)
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.amber)
                .child(answer_kind_label(kind)),
        )
        .child(div().min_w_0().truncate().child(hint))
}

fn answer_alternates_row(answer: &Answer, palette: &Palette) -> Div {
    let text = answer
        .alternates
        .iter()
        .map(|alt| format!("{} {}", alternate_label(alt.kind), alt.value))
        .collect::<Vec<_>>()
        .join("   ·   ");
    div()
        .min_w_0()
        .truncate()
        .h(px(15.0))
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.muted)
        .font_features(tabular_numerals())
        .child(text)
}

pub(super) fn answer_kind_label(kind: AnswerKind) -> String {
    match kind {
        AnswerKind::Math => l10n::text("answer-kind-math"),
        AnswerKind::Units => l10n::text("answer-kind-units"),
    }
}

pub(super) fn alternate_label(kind: AlternateKind) -> String {
    match kind {
        AlternateKind::Hex => l10n::text("answer-alt-hex"),
        AlternateKind::Binary => l10n::text("answer-alt-binary"),
    }
}

pub(super) fn tabular_numerals() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}
