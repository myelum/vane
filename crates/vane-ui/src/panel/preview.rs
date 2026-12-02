//! Precision Split right preview pane GPUI renderer.
//!
//! Renders bounded text snippets (`<= 16 KiB`), highlighted `rg:` content context, folder
//! listings, calm notices, instant answers, and structured metadata grids using semantic
//! theme tokens and Fluent `.ftl` copy with zero synchronous disk I/O on the UI thread.

use std::path::Path;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Div, FontWeight, Role, SharedString, TestSupportExt, div, px,
};
use vane_core::instant::{Answer, group_number};
use vane_core::rank::{Item, Kind, Slot, Target};
use vane_core::verbatim::display_text;

use super::Panel;
use super::instant::{alternate_label, answer_kind_label, tabular_numerals};
use super::list::{highlighted_title, render_icon_tile};
pub use super::preview_model::{
    PreviewBody, PreviewData, PreviewDetail, PreviewDetailKey, PreviewFolderEntry, PreviewItemKind,
    PreviewLine, PreviewNotice, PreviewReply, PreviewRequest, PreviewValue, middle_path,
};
use crate::l10n;
use crate::theme::{Palette, VaneTheme, metrics, motion};

impl Panel {
    pub(super) fn render_preview_pane(
        &self,
        reduce_motion: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = VaneTheme::get(cx).palette;
        let (state_key, body) = match self.results.slot(self.selected_slot) {
            Some(Slot::Item(item)) => (
                "preview-item",
                render_item_preview(item, self.preview_data.as_ref(), &palette, cx),
            ),
            Some(Slot::Answer(answer)) => {
                ("preview-answer", render_answer_preview(answer, &palette))
            }
            None => ("preview-empty", render_empty_preview(&palette)),
        };
        let card = div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body);
        div()
            .id("preview")
            .role(Role::Region)
            .aria_label(SharedString::from(l10n::text("preview-region-label")))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(palette.pane)
            .child(motion::settle(card, state_key, reduce_motion))
            .test_support()
    }
}

fn render_item_preview(
    item: &Item,
    preview: Option<&PreviewData>,
    palette: &Palette,
    cx: &App,
) -> AnyElement {
    let mono_font = KitTheme::global(cx).mono_font_family.clone();
    let content = match preview {
        Some(data) => render_body(&data.body, mono_font, palette),
        None => render_status_box("preview-loading", l10n::text("preview-loading"), palette),
    };
    let details = preview
        .filter(|data| !data.details.is_empty())
        .map(|data| render_details_grid(&data.details, palette));

    preview_column()
        .child(render_title_block(item, palette, cx))
        .child(
            div()
                .id("preview-body")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .child(content)
                .test_support(),
        )
        .children(details)
        .into_any_element()
}

fn render_answer_preview(answer: &Answer, palette: &Palette) -> AnyElement {
    let mut rows = vec![(l10n::text("preview-meta-expression"), answer.input.clone())];
    for alt in &answer.alternates {
        rows.push((alternate_label(alt.kind), alt.value.clone()));
    }
    let spoken = format!("{} = {}", answer.input, answer.result);
    preview_column()
        .id("preview-answer")
        .role(Role::Status)
        .aria_label(SharedString::from(spoken))
        .child(
            div()
                .text_size(metrics::TEXT_TINY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.amber)
                .child(answer_kind_label(answer.kind)),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_RESULT)
                .line_height(px(36.0))
                .font_weight(FontWeight::SEMIBOLD)
                .font_features(tabular_numerals())
                .text_color(palette.text)
                .child(answer.result.clone()),
        )
        .child(div().flex_1().min_h_0())
        .child(render_labeled_grid(&rows, palette))
        .test_support()
        .into_any_element()
}

fn render_empty_preview(palette: &Palette) -> AnyElement {
    let title = l10n::text("preview-empty-title");
    div()
        .id("preview-empty")
        .role(Role::Status)
        .aria_label(SharedString::from(title.clone()))
        .flex_1()
        .min_w_0()
        .px(px(20.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .child(
            Icon::new(IconName::Eye)
                .size(px(22.0))
                .text_color(palette.muted),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_SMALL)
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(title),
        )
        .child(
            div()
                .min_w_0()
                .text_center()
                .text_size(metrics::TEXT_TINY)
                .text_color(palette.muted)
                .child(l10n::text("preview-empty-hint")),
        )
        .test_support()
        .into_any_element()
}

fn render_title_block(item: &Item, palette: &Palette, cx: &App) -> Div {
    let title = match (&item.kind, item.path()) {
        (Kind::Line, Some(path)) => path.file_name().map_or_else(
            || item.title.clone(),
            |name| name.to_string_lossy().into_owned(),
        ),
        _ => item.title.clone(),
    };
    let folder = item
        .path()
        .and_then(|path| path.parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(crumbs);

    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(px(5.0))
        .child(
            div()
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(10.0))
                .child(render_icon_tile(
                    item,
                    metrics::PREVIEW_ICON_TILE,
                    palette,
                    cx,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text)
                                .child(title),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(metrics::TEXT_TINY)
                                .text_color(palette.muted)
                                .child(item_kind_subtitle(item)),
                        ),
                ),
        )
        .children(folder.map(|text| {
            div()
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_TINY)
                .text_color(palette.muted)
                .child(text)
        }))
}

fn render_body(body: &PreviewBody, mono_font: SharedString, palette: &Palette) -> AnyElement {
    match body {
        PreviewBody::Text {
            lines,
            highlight_line,
            truncated,
        } => render_snippet(lines, *highlight_line, *truncated, mono_font, palette),
        PreviewBody::Folder { entries, more } => render_folder_list(entries, *more, palette),
        PreviewBody::Notice(notice) => {
            render_status_box("preview-notice", notice_text(notice), palette)
        }
    }
}

fn render_snippet(
    lines: &[PreviewLine],
    highlight_line: Option<u64>,
    truncated: bool,
    mono_font: SharedString,
    palette: &Palette,
) -> AnyElement {
    let rows = lines
        .iter()
        .map(|line| render_snippet_line(line, Some(line.number) == highlight_line, palette));
    let caption = truncated.then(|| {
        div()
            .flex_none()
            .px(px(8.0))
            .pt(px(4.0))
            .border_t_1()
            .border_color(palette.hairline)
            .text_size(metrics::TEXT_TINY)
            .text_color(palette.muted)
            .child(l10n::text("preview-truncated"))
    });

    preview_well(palette)
        .py(px(6.0))
        .font_family(mono_font)
        .text_size(metrics::TEXT_TINY)
        .line_height(px(17.0))
        .child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(rows),
        )
        .children(caption)
        .into_any_element()
}

fn render_snippet_line(line: &PreviewLine, marked: bool, palette: &Palette) -> AnyElement {
    let content = div()
        .flex_1()
        .min_w_0()
        .truncate()
        .text_color(palette.text)
        .map(|el| {
            if line.highlight_ranges.is_empty() {
                el.child(line.text.clone())
            } else {
                el.child(highlighted_title(
                    &line.text,
                    &line.highlight_ranges,
                    palette,
                ))
            }
        });
    let line_num = div()
        .w(px(30.0))
        .flex_none()
        .text_right()
        .font_features(tabular_numerals())
        .text_color(if marked { palette.amber } else { palette.muted })
        .when(marked, |num| num.font_weight(FontWeight::SEMIBOLD))
        .child(line.number.to_string());

    let row = div()
        .relative()
        .flex()
        .flex_none()
        .min_w_0()
        .gap(px(8.0))
        .px(px(8.0))
        .when(marked, |el| {
            el.bg(palette.amber_wash).child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(2.0))
                    .bg(palette.amber),
            )
        })
        .child(line_num)
        .child(content);

    if marked {
        row.id("preview-highlight-line")
            .aria_label(SharedString::from(line.text.clone()))
            .test_support()
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

fn render_folder_list(
    entries: &[PreviewFolderEntry],
    more: usize,
    palette: &Palette,
) -> AnyElement {
    let rows = entries.iter().map(|entry| {
        let icon = if entry.is_dir {
            IconName::Folder
        } else {
            IconName::File
        };
        div()
            .flex()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap(px(8.0))
            .h(px(22.0))
            .child(Icon::new(icon).size(px(13.0)).text_color(palette.muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(palette.text)
                    .child(entry.name.clone()),
            )
    });
    let overflow = (more > 0).then(|| {
        div()
            .flex_none()
            .h(px(22.0))
            .text_color(palette.muted)
            .child(l10n::format(
                "preview-more-items",
                &[("count", &format_thousands(more as u64))],
            ))
    });

    preview_well(palette)
        .px(px(10.0))
        .py(px(6.0))
        .text_size(metrics::TEXT_SMALL)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(rows)
                .children(overflow),
        )
        .into_any_element()
}

fn render_status_box(id: &'static str, text: String, palette: &Palette) -> AnyElement {
    preview_well(palette)
        .id(id)
        .role(Role::Status)
        .aria_label(SharedString::from(text.clone()))
        .px(px(12.0))
        .py(px(10.0))
        .justify_center()
        .child(
            div()
                .min_w_0()
                .text_size(metrics::TEXT_SMALL)
                .text_color(palette.muted)
                .child(text),
        )
        .test_support()
        .into_any_element()
}

fn render_details_grid(details: &[PreviewDetail], palette: &Palette) -> Div {
    let pairs: Vec<(String, String)> = details
        .iter()
        .map(|detail| (detail_label(detail.key), detail_value(&detail.value)))
        .collect();
    render_labeled_grid(&pairs, palette)
}

fn render_labeled_grid(rows: &[(String, String)], palette: &Palette) -> Div {
    let items = rows.iter().map(|(label, value)| {
        div()
            .flex()
            .min_w_0()
            .gap(px(8.0))
            .text_size(metrics::TEXT_TINY)
            .child(
                div()
                    .w(px(64.0))
                    .flex_none()
                    .truncate()
                    .text_color(palette.muted)
                    .child(label.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_features(tabular_numerals())
                    .text_color(palette.text)
                    .child(value.clone()),
            )
    });

    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(px(3.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(palette.hairline)
        .children(items)
}

fn preview_column() -> Div {
    div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
}

fn preview_well(palette: &Palette) -> Div {
    div()
        .size_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .rounded(metrics::RADIUS_SM)
        .bg(palette.well)
        .border_1()
        .border_color(palette.hairline)
}

fn item_kind_subtitle(item: &Item) -> String {
    match &item.target {
        Target::Line { line, .. } => {
            l10n::format("preview-line-number", &[("line", &format_thousands(*line))])
        }
        Target::App(_) => l10n::text("preview-kind-app"),
        Target::Window(_) => l10n::text("preview-kind-window"),
        Target::Command(_) => l10n::text("preview-kind-action"),
        Target::Path(path) if item.kind == Kind::File => path.extension().map_or_else(
            || l10n::text("preview-kind-file"),
            |ext| {
                l10n::format(
                    "preview-kind-ext",
                    &[("ext", &ext.to_string_lossy().to_uppercase())],
                )
            },
        ),
        Target::Path(_) => l10n::text("preview-kind-folder"),
    }
}

fn notice_text(notice: &PreviewNotice) -> String {
    match notice {
        PreviewNotice::EmptyFile => l10n::text("preview-empty-file"),
        PreviewNotice::EmptyFolder => l10n::text("preview-empty-folder"),
        PreviewNotice::BinaryFile => l10n::text("preview-binary-file"),
        PreviewNotice::ImageDeferred => l10n::text("preview-image-deferred"),
        PreviewNotice::CloudPlaceholder => l10n::text("preview-cloud-placeholder"),
        PreviewNotice::SymlinkSkipped => l10n::text("preview-symlink-skipped"),
        PreviewNotice::NoAccess => l10n::text("preview-no-access"),
        PreviewNotice::Missing => l10n::text("preview-missing"),
        PreviewNotice::Description(text) => text.clone(),
    }
}

fn detail_label(key: PreviewDetailKey) -> String {
    let ftl_key = match key {
        PreviewDetailKey::Type => "preview-meta-type",
        PreviewDetailKey::Line => "preview-meta-line",
        PreviewDetailKey::Size => "preview-meta-size",
        PreviewDetailKey::Items => "preview-meta-items",
        PreviewDetailKey::Modified => "preview-meta-modified",
        PreviewDetailKey::Location => "preview-meta-location",
        PreviewDetailKey::Runs => "preview-meta-runs",
        PreviewDetailKey::Where => "preview-meta-where",
        PreviewDetailKey::Expression => "preview-meta-expression",
    };
    l10n::text(ftl_key)
}

fn detail_value(value: &PreviewValue) -> String {
    match value {
        PreviewValue::Kind(kind) => item_kind_label(*kind),
        PreviewValue::FileExtension(ext) => {
            l10n::format("preview-kind-ext", &[("ext", &ext.to_uppercase())])
        }
        PreviewValue::ImageExtension(ext) => {
            l10n::format("preview-kind-image-ext", &[("ext", &ext.to_uppercase())])
        }
        PreviewValue::Count(count) => format_thousands(*count),
        PreviewValue::Path(path) => middle_path(path, 36),
        PreviewValue::Text(text) => text.clone(),
    }
}

fn item_kind_label(kind: PreviewItemKind) -> String {
    let key = match kind {
        PreviewItemKind::File => "preview-kind-file",
        PreviewItemKind::Folder => "preview-kind-folder",
        PreviewItemKind::Image => "preview-kind-image",
        PreviewItemKind::App => "preview-kind-app",
        PreviewItemKind::Window => "preview-kind-window",
        PreviewItemKind::Action => "preview-kind-action",
    };
    l10n::text(key)
}

fn format_thousands(value: u64) -> String {
    group_number(&value.to_string())
}

pub(super) fn crumbs(folder: &Path) -> String {
    let raw = display_text(folder);
    middle_path(&raw, 42)
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" › ")
}
