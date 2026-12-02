//! Virtualized grouped result list with match-range highlighting and empty states.
//!
//! Renders variable-height entries (instant answer card, section headings, and ranked rows)
//! through GPUI's native `list()` element so large result sets paint only visible rows.

use std::ops::Range;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight, HighlightStyle, Role,
    SharedString, StyledText, TestSupportExt, div, list, px,
};
use vane_core::instant::Answer;
use vane_core::query::{Command, Intent, Revision, TargetId};
use vane_core::rank::{ContentSummary, Item, Kind, MatchRange, Results, Section, Target};

use super::Panel;
use super::instant::{AnswerCardState, render_answer_card, tabular_numerals};
use crate::l10n;
use crate::theme::{Palette, VaneTheme, metrics};

/// Rendered row identity verified before selecting or double-click activating a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowClickTarget {
    /// Flattened selectable slot index rendered for this row.
    pub slot_index: usize,
    /// Panel revision at the time the row was rendered.
    pub revision: Revision,
    /// Stable [`TargetId`] rendered in `slot_index`.
    pub target_id: TargetId,
}

/// One flattened virtualized entry in the result list.
#[derive(Debug, Clone)]
pub(super) enum ListEntry {
    /// Instant answer card at selectable slot 0.
    Answer { answer: Answer, superseded: bool },
    /// Non-selectable section heading above a group of rows.
    Heading {
        section: Section,
        summary: Option<ContentSummary>,
    },
    /// Ranked result row at `slot_index`.
    Row { slot_index: usize, item: Item },
}

/// Build the flattened list entries for `results` and optional content summary.
pub(super) fn build_entries(
    results: &Results,
    content_summary: Option<ContentSummary>,
    answer_superseded: bool,
) -> Vec<ListEntry> {
    let mut entries = Vec::new();
    let mut slot_index = 0usize;
    if let Some(answer) = &results.answer {
        entries.push(ListEntry::Answer {
            answer: answer.clone(),
            superseded: answer_superseded,
        });
        slot_index += 1;
    }
    for group in &results.groups {
        let summary = (group.section == Section::Contents)
            .then_some(content_summary)
            .flatten();
        entries.push(ListEntry::Heading {
            section: group.section,
            summary,
        });
        for item in &group.items {
            entries.push(ListEntry::Row {
                slot_index,
                item: item.clone(),
            });
            slot_index += 1;
        }
    }
    entries
}

/// Map a selectable `slot_index` to its flattened `ListEntry` index for scrolling.
pub(super) fn entry_index_for_slot(entries: &[ListEntry], target_slot: usize) -> Option<usize> {
    entries.iter().position(|entry| match entry {
        ListEntry::Answer { .. } => target_slot == 0,
        ListEntry::Row { slot_index, .. } => *slot_index == target_slot,
        ListEntry::Heading { .. } => false,
    })
}

impl Panel {
    pub(super) fn render_list_body(
        &self,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = VaneTheme::get(cx).palette;
        if self.entries.is_empty() {
            return div()
                .id("results")
                .role(Role::ListBox)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .justify_center()
                .child(render_empty_state(&self.intent, &palette))
                .test_support()
                .into_any_element();
        }

        let entity = cx.entity();
        let virtual_list = list(self.list_state.clone(), move |ix, _window, cx| {
            render_entry(entity.clone(), ix, narrow, cx)
        })
        .size_full()
        .py(metrics::LIST_PADDING);

        div()
            .id("results")
            .role(Role::ListBox)
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(virtual_list)
            .test_support()
            .into_any_element()
    }
}

fn render_entry(entity: Entity<Panel>, ix: usize, narrow: bool, cx: &App) -> AnyElement {
    let palette = VaneTheme::get(cx).palette;
    let panel = entity.read(cx);
    let selected_slot = panel.selected_slot;
    let revision = panel.revision;
    let Some(entry) = panel.entries.get(ix) else {
        return div().into_any_element();
    };
    match entry {
        ListEntry::Answer { answer, superseded } => render_answer_card(
            entity.clone(),
            answer,
            AnswerCardState {
                revision,
                selected: selected_slot == 0,
                superseded: *superseded,
            },
            &palette,
            cx,
        ),
        ListEntry::Heading { section, summary } => {
            render_heading(*section, *summary, narrow, &palette)
        }
        ListEntry::Row { slot_index, item } => render_row(
            entity.clone(),
            RowLayout {
                slot_index: *slot_index,
                revision,
                selected: *slot_index == selected_slot,
                narrow,
            },
            item,
            &palette,
            cx,
        ),
    }
}

fn render_heading(
    section: Section,
    summary: Option<ContentSummary>,
    narrow: bool,
    palette: &Palette,
) -> AnyElement {
    let summary_text = (!narrow).then_some(summary).flatten().map(|info| {
        let key = if info.truncated {
            "section-content-summary-truncated"
        } else {
            "section-content-summary"
        };
        l10n::format(
            key,
            &[
                ("hits", &info.hits.to_string()),
                ("files", &info.files_searched.to_string()),
            ],
        )
    });

    div()
        .id(section_id(section))
        .h(metrics::SECTION)
        .px(if narrow { px(10.0) } else { px(14.0) })
        .pb(px(4.0))
        .flex()
        .items_end()
        .justify_between()
        .gap(px(8.0))
        .min_w_0()
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.muted)
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .child(section_label(section)),
        )
        .children(summary_text.map(|text| {
            div()
                .min_w_0()
                .truncate()
                .font_features(tabular_numerals())
                .child(text)
        }))
        .into_any_element()
}

#[derive(Clone, Copy)]
struct RowLayout {
    slot_index: usize,
    revision: Revision,
    selected: bool,
    narrow: bool,
}

fn render_row(
    entity: Entity<Panel>,
    layout: RowLayout,
    item: &Item,
    palette: &Palette,
    cx: &App,
) -> AnyElement {
    let RowLayout {
        slot_index,
        revision,
        selected,
        narrow,
    } = layout;
    let rendered_id = item.id.clone();
    let hover = palette.hover;
    let accent_bar = selected.then(|| {
        div()
            .absolute()
            .left_0()
            .top(px(9.0))
            .bottom(px(9.0))
            .w(px(3.0))
            .rounded_full()
            .bg(palette.amber)
    });
    let show_badge = !narrow && !item.badge.is_empty();

    div()
        .id(("row", slot_index))
        .role(Role::ListBoxOption)
        .aria_selected(selected)
        .aria_label(SharedString::from(item.title.clone()))
        .relative()
        .h(metrics::ROW)
        .mx(metrics::LIST_PADDING)
        .px(if narrow { px(8.0) } else { px(10.0) })
        .flex()
        .items_center()
        .gap(if narrow { px(8.0) } else { px(10.0) })
        .min_w_0()
        .overflow_hidden()
        .rounded(metrics::RADIUS_SM)
        .border_1()
        .map(|row| {
            if selected {
                row.bg(palette.selected).border_color(palette.amber_line)
            } else {
                row.border_color(palette.clear)
                    .hover(move |style| style.bg(hover))
            }
        })
        .cursor_pointer()
        .on_click(move |event: &ClickEvent, window, cx| {
            let click_target = RowClickTarget {
                slot_index,
                revision,
                target_id: rendered_id.clone(),
            };
            entity.update(cx, |panel, cx| {
                let _ = panel.handle_row_click(click_target, event.click_count(), window, cx);
            });
        })
        .children(accent_bar)
        .child(render_icon_tile(item, metrics::ICON_TILE, palette, cx))
        .child(render_row_text(item, palette))
        .children(show_badge.then(|| {
            div()
                .flex_none()
                .text_size(metrics::TEXT_TINY)
                .text_color(palette.muted)
                .font_features(tabular_numerals())
                .child(item.badge.clone())
        }))
        .test_support()
        .into_any_element()
}

fn render_row_text(item: &Item, palette: &Palette) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .min_w_0()
                .truncate()
                .line_height(px(18.0))
                .text_color(palette.text)
                .child(highlighted_title(&item.title, &item.match_ranges, palette)),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_SMALL)
                .line_height(px(16.0))
                .text_color(palette.muted)
                .child(item.detail.clone()),
        )
}

pub(super) fn render_icon_tile(
    item: &Item,
    tile_size: gpui_kit::Pixels,
    palette: &Palette,
    cx: &App,
) -> Div {
    let mono_font = KitTheme::global(cx).mono_font_family.clone();
    let base = div()
        .flex_none()
        .size(tile_size)
        .flex()
        .items_center()
        .justify_center()
        .rounded(metrics::RADIUS_SM)
        .bg(palette.well)
        .border_1()
        .border_color(palette.hairline)
        .text_color(palette.muted);

    match item.kind {
        Kind::File => match file_extension(item) {
            Some(ext) => base
                .font_family(mono_font)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(8.5))
                .child(ext),
            None => base.child(row_icon(IconName::File)),
        },
        Kind::Folder => base.child(row_icon(IconName::Folder)),
        Kind::App => base
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text)
            .child(leading_initial(&item.title)),
        Kind::Window => base.child(row_icon(IconName::Frame)),
        Kind::Line => base.child(row_icon(IconName::FileText)),
        Kind::Action => base.child(row_icon(command_icon(&item.target))),
    }
}

fn render_empty_state(intent: &Intent, palette: &Palette) -> impl IntoElement + use<> {
    let (title_key, hint_key) = match intent {
        Intent::Browse => ("empty-browse-title", "empty-browse-hint"),
        Intent::Find { .. } | Intent::Calculate { .. } | Intent::Contents { .. } => {
            ("empty-no-results-title", "empty-no-results-hint")
        }
    };
    let title = l10n::text(title_key);
    div()
        .id("empty-state")
        .role(Role::Status)
        .aria_label(SharedString::from(title.clone()))
        .px(px(20.0))
        .py(px(24.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .min_w_0()
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(title),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_SMALL)
                .text_color(palette.muted)
                .child(l10n::text(hint_key)),
        )
        .test_support()
}

/// Build `StyledText` highlighting validated UTF-8 byte ranges from `MatchRange`.
pub(super) fn highlighted_title(
    title: &str,
    ranges: &[MatchRange],
    palette: &Palette,
) -> StyledText {
    let style = HighlightStyle {
        color: Some(palette.amber),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    };
    let valid: Vec<(Range<usize>, HighlightStyle)> = safe_byte_ranges(title, ranges)
        .into_iter()
        .map(|range| (range, style))
        .collect();
    StyledText::new(title.to_owned()).with_highlights(valid)
}

/// Clamp and validate `MatchRange` byte slices so highlights never panic on boundary mismatches.
pub(super) fn safe_byte_ranges(title: &str, ranges: &[MatchRange]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    let mut prev_end = 0usize;
    for part in ranges {
        let start = part.bytes.start;
        let end = part.bytes.end;
        if start >= end
            || start < prev_end
            || end > title.len()
            || !title.is_char_boundary(start)
            || !title.is_char_boundary(end)
        {
            continue;
        }
        prev_end = end;
        out.push(start..end);
    }
    out
}

fn row_icon(name: IconName) -> Icon {
    Icon::new(name).size(px(15.0))
}

fn file_extension(item: &Item) -> Option<String> {
    item.path()
        .and_then(|path| path.extension())
        .map(|ext| ext.to_string_lossy().to_uppercase())
        .filter(|ext| !ext.is_empty() && ext.len() <= 4)
}

fn leading_initial(title: &str) -> String {
    title
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_default()
}

/// Map built-in commands exclusively to icons bundled in `gpui-kit-assets` (`default-icons.txt`).
pub(crate) fn command_icon(target: &Target) -> IconName {
    match target {
        Target::Command(Command::LockScreen) => IconName::Ban,
        Target::Command(Command::SystemSettings) => IconName::Settings2,
        Target::Command(Command::CycleTheme) => IconName::Sun,
        Target::Command(Command::ToggleGlass) => IconName::Eye,
        Target::Command(Command::ToggleMotion) => IconName::Pause,
        Target::Command(Command::ReconnectIndex) => IconName::RefreshCw,
        Target::Command(Command::RescanFiles) => IconName::HardDrive,
        Target::Command(Command::Quit) => IconName::Close,
        _ => IconName::Play,
    }
}

fn section_id(section: Section) -> &'static str {
    match section {
        Section::Recent => "heading-recent",
        Section::Apps => "heading-apps",
        Section::Folders => "heading-folders",
        Section::Files => "heading-files",
        Section::Contents => "heading-content",
        Section::Windows => "heading-windows",
        Section::Actions => "heading-actions",
    }
}

fn section_label(section: Section) -> String {
    match section {
        Section::Recent => l10n::text("section-recent"),
        Section::Apps => l10n::text("section-apps"),
        Section::Folders => l10n::text("section-folders"),
        Section::Files => l10n::text("section-files"),
        Section::Contents => l10n::text("section-content"),
        Section::Windows => l10n::text("section-windows"),
        Section::Actions => l10n::text("section-actions"),
    }
}
