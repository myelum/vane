//! Main Vane launcher search panel view.
//!
//! Coordinates the search header, scope strip, virtualized grouped result list,
//! instant answer card, keyboard navigation, and Deep Water light/dark theming.

mod drawer;
mod drawer_state;
mod header;
mod instant;
mod keys;
mod list;
pub mod preview;
mod preview_model;
mod state;

#[cfg(test)]
#[path = "drawer_tests.rs"]
mod actions_drawer;
#[cfg(test)]
#[path = "preview_tests.rs"]
mod preview_pane;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, ListAlignment, ListState, MouseButton, Subscription,
    TestSupportExt, Window, div, px, relative,
};
use vane_core::actions::ActionRequest;
use vane_core::query::{Intent, Revision, Scope, TargetId};
use vane_core::rank::{Found, Results, Target};

pub use keys::{KEY_CONTEXT, init};
pub use list::RowClickTarget;
pub use preview::{
    PreviewBody, PreviewData, PreviewDetail, PreviewDetailKey, PreviewFolderEntry, PreviewItemKind,
    PreviewLine, PreviewNotice, PreviewReply, PreviewRequest, PreviewValue,
};

#[cfg(test)]
pub(crate) use drawer::action_icon;
#[cfg(test)]
pub(crate) use list::command_icon;

use drawer_state::DrawerState;
use list::ListEntry;
use state::placeholder_for_scope;

use crate::theme::{self, Appearance, Mode, SystemAccessibility, VaneTheme, metrics, motion};

/// Callback invoked whenever the user edits the query into a new search key.
pub type QueryCallback = Arc<dyn Fn(Revision, &str, Scope, &Intent) + Send + Sync>;

/// Callback invoked when the user presses Enter on a current-revision instant answer.
pub type CopyAnswerCallback = Arc<dyn Fn(Revision, &str) + Send + Sync>;

/// Callback invoked when the user activates a ranked result row.
pub type ActivateItemCallback = Arc<dyn Fn(Revision, &TargetId, &Target, bool) + Send + Sync>;

/// Shared callback invoked when the user dispatches any typed action via Enter, shortcut, or drawer.
///
/// Returns `true` when the background worker accepted the request, or `false` if the dispatch
/// queue is full or unavailable so the panel can surface a visible failure notice.
pub type ActionCallback = Arc<dyn Fn(&ActionRequest) -> bool + Send + Sync>;

/// Callback invoked whenever selection changes or the panel hides and needs preview work updated.
pub type PreviewRequestCallback = Arc<dyn Fn(PreviewRequest) + Send + Sync>;

/// Callback invoked when the user clicks Settings or presses `Ctrl+,` in the search panel.
pub type OpenSettingsCallback = Arc<dyn Fn() + Send + Sync>;

/// Connection/index status displayed in the header status pill.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PanelStatus {
    /// Launcher is idle and ready.
    #[default]
    Ready,
    /// Active provider search in progress.
    Searching,
    /// Connected to the background file index with a known file count.
    IndexReady {
        /// Indexed file count.
        files: u64,
    },
    /// Background index is currently building.
    IndexBuilding {
        /// Completion percentage (`0..=100`).
        percent: u8,
    },
    /// Running in local-only fallback coverage.
    Offline,
}

/// Configuration and optional callbacks for constructing a [`Panel`].
#[derive(Default)]
pub struct PanelConfig {
    /// Initial light/dark/glass appearance configuration.
    pub appearance: Appearance,
    /// Initial header status indicator.
    pub status: PanelStatus,
    /// Optional callback triggered on query key changes.
    pub on_query: Option<QueryCallback>,
    /// Optional sink triggered when a current instant answer is copied.
    pub on_copy_answer: Option<CopyAnswerCallback>,
    /// Optional sink triggered when a result row is activated.
    pub on_activate: Option<ActivateItemCallback>,
    /// Optional shared sink triggered for every typed Enter, shortcut, or drawer action.
    pub on_action: Option<ActionCallback>,
    /// Optional sink triggered when selection changes or the panel hides for async preview loads.
    pub on_preview_request: Option<PreviewRequestCallback>,
    /// Optional sink triggered when the user opens Settings from the search panel.
    pub on_open_settings: Option<OpenSettingsCallback>,
}

/// Typed events emitted by [`Panel`] for host window integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelEvent {
    /// Query text or intent changed and requires fresh results for `revision`.
    QueryChanged {
        /// New active search revision.
        revision: Revision,
        /// Raw text in the search field.
        raw: String,
        /// Selected scope strip entry.
        scope: Scope,
        /// Parsed typed intent.
        intent: Intent,
    },
    /// Current-revision instant answer text was copied via Enter or double-click.
    CopyAnswer {
        /// Revision that produced the copied answer.
        revision: Revision,
        /// Exact ungrouped copy string.
        text: String,
    },
    /// User activated a ranked result row.
    ActivateItem {
        /// Revision at activation time.
        revision: Revision,
        /// Stable target identity of the activated row.
        id: TargetId,
        /// Typed target payload.
        target: Target,
        /// `true` for Shift+Enter / secondary activation.
        secondary: bool,
    },
    /// User dispatched a typed action via Enter, direct shortcut, or the action drawer.
    Action(ActionRequest),
    /// User requested opening the Vane Settings Workbench (`Ctrl+,` or header gear button).
    OpenSettings,
    /// User pressed Escape on an already empty All-scope panel.
    Dismiss,
}

/// GPUI search panel view hosting the search input, scope strip, instant answer, and result list.
pub struct Panel {
    input: Entity<InputState>,
    list_state: ListState,
    appearance: Appearance,
    status: PanelStatus,
    status_notice: Option<String>,
    scope: Scope,
    intent: Intent,
    revision: Revision,
    found: Found,
    results: Results,
    answer_revision: Option<Revision>,
    entries: Vec<ListEntry>,
    selected_slot: usize,
    selected_target: Option<TargetId>,
    drawer: Option<DrawerState>,
    preview_revision: Revision,
    preview_target: Option<TargetId>,
    preview_data: Option<PreviewData>,
    preview_open_narrow: bool,
    summon_seq: u64,
    on_query: Option<QueryCallback>,
    on_copy_answer: Option<CopyAnswerCallback>,
    on_activate: Option<ActivateItemCallback>,
    on_action: Option<ActionCallback>,
    on_preview_request: Option<PreviewRequestCallback>,
    on_open_settings: Option<OpenSettingsCallback>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for Panel {}

impl Panel {
    /// Create a new search panel, apply its theme, and focus the search input.
    pub fn new(config: PanelConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder_for_scope(Scope::All)));
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_input_edited(window, cx);
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.apply_appearance(window, cx);
            }),
        ];
        let mut panel = Self {
            input,
            list_state: ListState::new(0, ListAlignment::Top, metrics::LIST_OVERDRAW),
            appearance: config.appearance,
            status: config.status,
            status_notice: None,
            scope: Scope::All,
            intent: Intent::Browse,
            revision: Revision(0),
            found: Found::default(),
            results: Results::default(),
            answer_revision: None,
            entries: Vec::new(),
            selected_slot: 0,
            selected_target: None,
            drawer: None,
            preview_revision: Revision(0),
            preview_target: None,
            preview_data: None,
            preview_open_narrow: false,
            summon_seq: 0,
            on_query: config.on_query,
            on_copy_answer: config.on_copy_answer,
            on_activate: config.on_activate,
            on_action: config.on_action,
            on_preview_request: config.on_preview_request,
            on_open_settings: config.on_open_settings,
            _subscriptions: subscriptions,
        };
        panel.apply_appearance(window, cx);
        panel.focus_input(window, cx);
        panel
    }

    /// Focus the search input field.
    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Prepare the panel for an incoming summon without performing any I/O or blocking work.
    ///
    /// Resets any leftover query/scope, bumps the summon animation counter, and focuses the input.
    pub fn prepare_summon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.summon_seq = self.summon_seq.wrapping_add(1);
        self.drawer = None;
        self.preview_open_narrow = false;
        let has_query = !self.input.read(cx).value().is_empty();
        if has_query || self.scope != Scope::All {
            self.scope = Scope::All;
            self.clear_query(window, cx);
        } else {
            self.sync_preview_for_selection();
            self.focus_input(window, cx);
            cx.notify();
        }
    }

    /// Observe window focus loss (`WM_ACTIVATE` inactive / blur) and emit [`PanelEvent::Dismiss`].
    pub fn observe_blur_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let subscription = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.on_hide(cx);
                cx.emit(PanelEvent::Dismiss);
            }
        });
        self._subscriptions.push(subscription);
    }

    /// Display a concise localized notice in the footer status slot.
    pub fn show_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.status_notice = Some(text.into());
        cx.notify();
    }

    /// Currently active footer status notice, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    /// Total number of summons prepared by this panel instance.
    #[must_use]
    pub const fn summon_count(&self) -> u64 {
        self.summon_seq
    }

    /// Active appearance configuration (user preferences plus OS accessibility overrides).
    #[must_use]
    pub const fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// Update the header status pill.
    pub fn set_status(&mut self, status: PanelStatus, cx: &mut Context<Self>) {
        if self.status != status {
            self.status = status;
            cx.notify();
        }
    }

    /// Replace the active appearance and refresh theme tokens immediately.
    pub fn set_appearance(
        &mut self,
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.appearance = appearance;
        self.apply_appearance(window, cx);
    }

    /// Refresh operating-system accessibility overrides without changing user preferences.
    pub fn set_accessibility(
        &mut self,
        accessibility: SystemAccessibility,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.appearance = self.appearance.with_accessibility(accessibility);
        self.apply_appearance(window, cx);
    }

    /// Emit a request to open Vane's Settings Workbench.
    pub fn open_settings(&self, cx: &mut Context<Self>) {
        if let Some(sink) = &self.on_open_settings {
            sink();
        }
        cx.emit(PanelEvent::OpenSettings);
    }

    /// Cycle between System, Light, and Dark themes.
    pub fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.appearance.choice = self.appearance.choice.next();
        self.apply_appearance(window, cx);
    }

    fn apply_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.appearance.mode(Mode::of(window.appearance()));
        let glass = self.appearance.glass_active();
        theme::apply(mode, glass, cx);
        cx.set_reduce_motion(self.appearance.reduce_motion_active());
        window.set_background_appearance(self.appearance.window_background());
        cx.notify();
    }
    fn render_body(
        &self,
        narrow: bool,
        compact_split: bool,
        reduce_motion: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if compact_split {
            return if self.preview_open_narrow {
                self.render_preview_pane(reduce_motion, cx)
                    .into_any_element()
            } else {
                self.render_list_body(narrow, cx).into_any_element()
            };
        }
        let palette = VaneTheme::get(cx).palette;
        div()
            .id("split-body")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(
                div()
                    .w(relative(metrics::SPLIT_LIST_RATIO))
                    .flex_none()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(palette.hairline)
                    .child(self.render_list_body(narrow, cx)),
            )
            .child(self.render_preview_pane(reduce_motion, cx))
            .test_support()
            .into_any_element()
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = VaneTheme::get(cx).palette;
        let ui_font = KitTheme::global(cx).font_family.clone();
        let viewport_w = window.viewport_size().width;
        let narrow = viewport_w < metrics::NARROW_THRESHOLD;
        let compact_split = viewport_w < metrics::SPLIT_THRESHOLD;
        let reduce_motion = self.appearance.reduce_motion_active();

        let panel = div()
            .id("vane-panel")
            .key_context(KEY_CONTEXT)
            .map(|root| keys::attach(root, cx))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus_input(window, cx)),
            )
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(palette.panel)
            .border_1()
            .border_color(palette.edge)
            .rounded(metrics::RADIUS)
            .font_family(ui_font)
            .text_size(metrics::TEXT_BODY)
            .text_color(palette.text)
            .child(self.render_header(narrow, cx))
            .child(self.render_scope_strip(narrow, cx))
            .child(self.render_body(narrow, compact_split, reduce_motion, cx))
            .child(self.render_footer(narrow, compact_split, cx))
            .children(self.render_drawer_overlay(narrow, reduce_motion, cx))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left(metrics::RADIUS)
                    .right(metrics::RADIUS)
                    .h(px(1.0))
                    .bg(palette.specular),
            )
            .test_support();
        motion::summon(panel, self.summon_seq, reduce_motion)
    }
}
