//! Search header, active scope badge, scope strip, and compact footer bar.
//!
//! Uses system fonts via `gpui-kit` defaults, Fluent `.ftl` copy, semantic theme tokens,
//! and explicit top/bottom corner radii to preserve clean rounded outer card corners.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{Context, Div, FontWeight, Hsla, Role, SharedString, TestSupportExt, div, px};
use vane_core::query::{Scope, effective_scope};
use vane_core::rank::count as scope_count;

use super::drawer::render_actions_toggle;
use super::instant::tabular_numerals;
use super::{Panel, PanelStatus};
use crate::l10n;
use crate::theme::{Palette, VaneTheme, metrics};

impl Panel {
    pub(super) fn render_header(
        &self,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = VaneTheme::get(cx).palette;
        let active_scope = effective_scope(&self.intent, self.scope);
        let badge =
            (active_scope != Scope::All).then(|| render_scope_badge(active_scope, &palette, cx));
        let has_text = !self.input.read(cx).value().is_empty();
        let clear = has_text.then(|| render_clear_button(&palette, cx));
        let status = (!narrow).then(|| self.render_status_pill(&palette));

        let field = Input::new(&self.input)
            .appearance(false)
            .bordered(false)
            .focus_bordered(false)
            .text_size(metrics::TEXT_INPUT);

        div()
            .id("panel-header")
            .flex_none()
            .h(metrics::HEADER)
            .px(if narrow { px(10.0) } else { px(16.0) })
            .flex()
            .items_center()
            .gap(if narrow { px(6.0) } else { px(10.0) })
            .rounded_t(metrics::RADIUS)
            .bg(palette.panel)
            .border_b_1()
            .border_color(palette.amber_line)
            .child(
                Icon::new(IconName::Search)
                    .size(px(18.0))
                    .text_color(palette.muted),
            )
            .children(badge)
            .child(div().flex_1().min_w_0().child(field))
            .children(clear)
            .children(status)
            .child(render_settings_button(&palette, cx))
            .test_support()
    }

    fn render_status_pill(&self, palette: &Palette) -> impl IntoElement + use<> {
        let (label, dot_color) = status_display(&self.status, palette);
        div()
            .id("status-pill")
            .role(Role::Status)
            .aria_label(SharedString::from(label.clone()))
            .flex_none()
            .h(px(24.0))
            .px(px(9.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded_full()
            .border_1()
            .border_color(palette.hairline)
            .text_size(metrics::TEXT_TINY)
            .text_color(palette.muted)
            .child(div().size(px(6.0)).rounded_full().bg(dot_color))
            .child(label)
            .test_support()
    }

    pub(super) fn render_scope_strip(
        &self,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = VaneTheme::get(cx).palette;
        let current = effective_scope(&self.intent, self.scope);
        let tabs: Vec<_> = Scope::ALL
            .into_iter()
            .map(|scope| self.render_scope_tab(scope, scope == current, narrow, &palette, cx))
            .collect();

        div()
            .id("scopes")
            .role(Role::TabList)
            .flex_none()
            .h(metrics::SCOPES)
            .px(if narrow { px(6.0) } else { px(10.0) })
            .flex()
            .items_center()
            .gap(px(2.0))
            .overflow_x_hidden()
            .bg(palette.chrome)
            .border_b_1()
            .border_color(palette.hairline)
            .children(tabs)
            .test_support()
    }

    /// Count badge text for `scope` (`"12"`, `"200+"`), or `None` when nothing was searched yet.
    pub(super) fn scope_count_label(&self, scope: Scope) -> Option<String> {
        scope_count(&self.found, &self.intent, scope)
            .map(|(n, more)| format!("{n}{}", if more { "+" } else { "" }))
    }

    fn render_scope_tab(
        &self,
        scope: Scope,
        selected: bool,
        narrow: bool,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let label = scope_label(scope);
        let count = (!narrow && scope != Scope::All)
            .then(|| self.scope_count_label(scope))
            .flatten();
        let (text, wash, hover, muted) = (
            palette.text,
            palette.amber_wash,
            palette.hover,
            palette.muted,
        );

        div()
            .id(scope_tab_id(scope))
            .role(Role::Tab)
            .aria_selected(selected)
            .aria_label(SharedString::from(label.clone()))
            .h(px(24.0))
            .px(if narrow { px(6.0) } else { px(9.0) })
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(5.0))
            .rounded(metrics::RADIUS_SM)
            .cursor_pointer()
            .text_size(if narrow {
                metrics::TEXT_TINY
            } else {
                metrics::TEXT_SMALL
            })
            .map(|tab| {
                if selected {
                    tab.bg(wash)
                        .text_color(text)
                        .font_weight(FontWeight::MEDIUM)
                } else {
                    tab.text_color(muted).hover(move |style| style.bg(hover))
                }
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_scope(scope, window, cx);
            }))
            .child(div().min_w_0().truncate().child(label))
            .children(count.map(|value| {
                div()
                    .flex_none()
                    .text_size(metrics::TEXT_TINY)
                    .text_color(muted)
                    .font_features(tabular_numerals())
                    .child(value)
            }))
            .test_support()
    }

    pub(super) fn render_footer(
        &self,
        narrow: bool,
        compact_split: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = VaneTheme::get(cx).palette;
        let has_query = !self.input.read(cx).value().is_empty() || self.scope != Scope::All;
        let drawer_open = self.is_drawer_open();
        let primary_label = if drawer_open {
            l10n::text("hint-enter-run")
        } else if self.is_answer_selected() {
            l10n::text("hint-enter-copy")
        } else {
            l10n::text("hint-enter-open")
        };
        let esc_label = if drawer_open {
            l10n::text("hint-escape-close")
        } else if has_query {
            l10n::text("hint-escape-clear")
        } else {
            l10n::text("hint-escape-hide")
        };
        let actions_toggle = (!self.results.is_empty())
            .then(|| render_actions_toggle(drawer_open, narrow, &palette, cx));
        let preview_toggle =
            compact_split.then(|| render_preview_toggle(self.preview_open_narrow, &palette, cx));

        let left = match &self.status_notice {
            Some(notice) => div()
                .id("footer-notice")
                .role(Role::Status)
                .aria_label(SharedString::from(notice.clone()))
                .min_w_0()
                .truncate()
                .text_size(metrics::TEXT_TINY)
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.amber)
                .child(notice.clone())
                .test_support()
                .into_any_element(),
            None => div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(key_hint(&l10n::text("key-enter"), &primary_label, &palette))
                .children((!narrow).then(|| {
                    key_hint(
                        &l10n::text("key-arrows"),
                        &l10n::text("hint-navigate"),
                        &palette,
                    )
                }))
                .into_any_element(),
        };

        div()
            .id("panel-footer")
            .flex_none()
            .h(metrics::FOOTER)
            .px(if narrow { px(10.0) } else { px(14.0) })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .rounded_b(metrics::RADIUS)
            .bg(palette.chrome)
            .border_t_1()
            .border_color(palette.hairline)
            .child(left)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .children(actions_toggle)
                    .children(preview_toggle)
                    .child(key_hint(&l10n::text("key-esc"), &esc_label, &palette)),
            )
            .test_support()
    }
}

fn render_preview_toggle(
    open: bool,
    palette: &Palette,
    cx: &mut Context<Panel>,
) -> impl IntoElement + use<> {
    let hover = palette.hover;
    let label = if open {
        l10n::text("preview-hide")
    } else {
        l10n::text("preview-show")
    };
    div()
        .id("preview-toggle")
        .role(Role::Button)
        .aria_selected(open)
        .aria_label(SharedString::from(l10n::text("preview-toggle-aria")))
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
            this.toggle_preview(cx);
            this.focus_input(window, cx);
        }))
        .child(Icon::new(IconName::Eye).size(px(12.0)).text_color(if open {
            palette.amber
        } else {
            palette.muted
        }))
        .child(label)
        .test_support()
}

fn render_scope_badge(
    scope: Scope,
    palette: &Palette,
    cx: &mut Context<Panel>,
) -> impl IntoElement + use<> {
    let hover = palette.hover;
    let label = scope_label(scope);
    div()
        .id("scope-badge")
        .role(Role::Button)
        .aria_label(SharedString::from(l10n::text("scope-remove-filter")))
        .flex_none()
        .h(px(24.0))
        .pl(px(8.0))
        .pr(px(6.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .rounded(metrics::RADIUS_SM)
        .bg(palette.amber_wash)
        .text_size(metrics::TEXT_SMALL)
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(|this, _, window, cx| {
            this.set_scope(Scope::All, window, cx);
        }))
        .child(label)
        .child(
            Icon::new(IconName::Close)
                .size(px(11.0))
                .text_color(palette.muted),
        )
        .test_support()
}

fn render_settings_button(palette: &Palette, cx: &mut Context<Panel>) -> impl IntoElement + use<> {
    let hover = palette.hover;
    div()
        .id("open-settings")
        .role(Role::Button)
        .aria_label(SharedString::from(l10n::text("panel-open-settings")))
        .flex_none()
        .size(px(24.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(metrics::RADIUS_SM)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(|this, _, _, cx| {
            this.open_settings(cx);
        }))
        .child(
            Icon::new(IconName::Settings)
                .size(px(14.0))
                .text_color(palette.muted),
        )
        .test_support()
}

fn render_clear_button(palette: &Palette, cx: &mut Context<Panel>) -> impl IntoElement + use<> {
    let hover = palette.hover;
    div()
        .id("search-clear")
        .role(Role::Button)
        .aria_label(SharedString::from(l10n::text("search-clear")))
        .flex_none()
        .size(px(24.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(metrics::RADIUS_SM)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(|this, _, window, cx| {
            this.clear_query(window, cx);
        }))
        .child(
            Icon::new(IconName::Close)
                .size(px(13.0))
                .text_color(palette.muted),
        )
        .test_support()
}

fn key_hint(key: &str, label: &str, palette: &Palette) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(metrics::TEXT_TINY)
        .text_color(palette.muted)
        .child(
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
                .child(key.to_owned()),
        )
        .child(label.to_owned())
}

fn status_display(status: &PanelStatus, palette: &Palette) -> (String, Hsla) {
    match status {
        PanelStatus::Ready => (l10n::text("status-ready"), palette.success),
        PanelStatus::Searching => (l10n::text("status-searching"), palette.amber),
        PanelStatus::IndexReady { files } => (
            l10n::format("status-index-ready", &[("count", &compact_count(*files))]),
            palette.success,
        ),
        PanelStatus::IndexBuilding { percent } => (
            l10n::format(
                "status-index-building",
                &[("percent", &percent.to_string())],
            ),
            palette.warning,
        ),
        PanelStatus::Offline => (l10n::text("status-offline"), palette.warning),
    }
}

fn compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(super) fn scope_tab_id(scope: Scope) -> &'static str {
    match scope {
        Scope::All => "scope-all",
        Scope::Files => "scope-files",
        Scope::Apps => "scope-apps",
        Scope::Content => "scope-content",
        Scope::Windows => "scope-windows",
        Scope::Actions => "scope-actions",
    }
}

pub(super) fn scope_label(scope: Scope) -> String {
    match scope {
        Scope::All => l10n::text("scope-all"),
        Scope::Files => l10n::text("scope-files"),
        Scope::Apps => l10n::text("scope-apps"),
        Scope::Content => l10n::text("scope-content"),
        Scope::Windows => l10n::text("scope-windows"),
        Scope::Actions => l10n::text("scope-actions"),
    }
}
