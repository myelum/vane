//! Panel state transitions, revision gating, stable `TargetId` tracking, and copy guards.
//!
//! Ensures stale older-revision results and superseded instant answers are never applied
//! or copied, while keyboard navigation keeps text input focus intact.

use gpui_kit::{Context, Focusable, Window};
use vane_core::actions::{ActionId, ActionRequest, ActionTarget};
use vane_core::instant::Answer;
use vane_core::query::{Intent, QueryKey, Revision, Scope, TargetId, parse};
use vane_core::rank::{Found, Results, Slot, compose};

use super::list::{build_entries, entry_index_for_slot};
use super::preview::{PreviewData, PreviewReply, PreviewRequest};
use super::{Panel, PanelEvent};
use crate::l10n;

impl Panel {
    /// Current raw search input string.
    #[must_use]
    pub fn query_text(&self, cx: &Context<Self>) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Active search/view revision.
    #[must_use]
    pub const fn revision(&self) -> Revision {
        self.revision
    }

    /// Active selected scope strip entry.
    #[must_use]
    pub const fn scope(&self) -> Scope {
        self.scope
    }

    /// Active parsed intent for the current query and scope.
    #[must_use]
    pub fn intent(&self) -> &Intent {
        &self.intent
    }

    /// Currently composed display results.
    #[must_use]
    pub fn results(&self) -> &Results {
        &self.results
    }

    /// Currently selected flattened slot index.
    #[must_use]
    pub const fn selected_slot(&self) -> usize {
        self.selected_slot
    }

    /// Stable `TargetId` of the currently selected result row, or `None` when on an answer or empty.
    #[must_use]
    pub fn selected_target(&self) -> Option<&TargetId> {
        self.selected_target.as_ref()
    }

    /// Monotonic revision tagging the active async preview request.
    #[must_use]
    pub const fn preview_revision(&self) -> Revision {
        self.preview_revision
    }

    /// Stable `TargetId` whose preview is currently active or loading, if any.
    #[must_use]
    pub fn preview_target(&self) -> Option<&TargetId> {
        self.preview_target.as_ref()
    }

    /// Loaded preview payload currently held for the selected row, if any.
    #[must_use]
    pub fn preview_data(&self) -> Option<&PreviewData> {
        self.preview_data.as_ref()
    }

    /// Total UTF-8 bytes held in the active preview buffer (`0` when released or cleared).
    #[must_use]
    pub fn held_preview_bytes(&self) -> usize {
        self.preview_data
            .as_ref()
            .map_or(0, PreviewData::buffer_bytes)
    }

    /// `true` when narrow-width compact mode currently displays the preview pane.
    #[must_use]
    pub const fn is_preview_open_narrow(&self) -> bool {
        self.preview_open_narrow
    }

    /// Toggle the compact narrow-width preview pane on or off.
    pub fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        self.preview_open_narrow = !self.preview_open_narrow;
        cx.notify();
    }

    /// Apply an async preview reply if its `(revision, target_id)` still matches selection.
    ///
    /// Returns `false` and drops the reply when stale, mismatched, or after hide/selection change.
    pub fn apply_preview(&mut self, reply: PreviewReply, cx: &mut Context<Self>) -> bool {
        if reply.revision != self.preview_revision
            || self.preview_target.as_ref() != Some(&reply.target_id)
        {
            return false;
        }
        self.preview_data = Some(reply.data);
        cx.notify();
        true
    }

    /// Invalidate in-flight preview work and release all held preview buffers immediately on hide.
    pub fn on_hide(&mut self, cx: &mut Context<Self>) {
        self.drawer = None;
        self.preview_open_narrow = false;
        self.preview_data = None;
        self.preview_target = None;
        self.preview_revision = self.preview_revision.next();
        self.emit_preview_request(PreviewRequest::Clear {
            revision: self.preview_revision,
        });
        cx.notify();
    }

    /// `true` when the search text field currently holds keyboard focus in `window`.
    #[must_use]
    pub fn is_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    /// `true` when slot 0 is an instant answer card.
    #[must_use]
    pub const fn is_answer_selected(&self) -> bool {
        self.selected_slot == 0 && self.results.answer.is_some()
    }

    /// `true` only when a visible instant answer belongs to the active `self.revision`.
    #[must_use]
    pub fn is_answer_current(&self) -> bool {
        self.results.answer.is_some() && self.answer_revision == Some(self.revision)
    }

    /// Replace the input value programmatically as if the user edited it.
    pub fn set_query(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(text.to_owned(), window, cx);
        });
        self.on_input_edited(window, cx);
    }

    /// Clear the input text and keep focus on the search input.
    pub fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_query("", window, cx);
        self.focus_input(window, cx);
    }

    /// Switch the active scope strip tab, recomposing existing rows when the query key matches.
    pub fn set_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.query_text(cx);
        let stripped = ["rg:", "in:", "> "]
            .iter()
            .find_map(|prefix| raw.trim_start().strip_prefix(prefix));
        self.scope = scope;
        if let Some(rest) = stripped {
            let cleaned = rest.trim_start().to_owned();
            self.set_query(&cleaned, window, cx);
        } else {
            self.on_input_edited(window, cx);
        }
        self.focus_input(window, cx);
    }

    /// Apply an unscoped `Found` batch for `revision`. Drops any stale older revision.
    pub fn apply_found(
        &mut self,
        revision: Revision,
        mut found: Found,
        cx: &mut Context<Self>,
    ) -> bool {
        if revision != self.revision {
            return false;
        }
        if found.answer.is_some() {
            self.answer_revision = Some(revision);
        } else if self.answer_revision == Some(revision) {
            // Preserve a calculator answer already delivered for this same revision.
            found.answer = self.found.answer.take();
        } else {
            self.answer_revision = None;
        }
        self.found = found;
        self.recompose(true, cx);
        true
    }

    /// Apply an instant calculator `Answer` update for `revision`. Drops any stale older revision.
    pub fn apply_answer(
        &mut self,
        revision: Revision,
        answer: Option<Answer>,
        cx: &mut Context<Self>,
    ) -> bool {
        if revision != self.revision {
            return false;
        }
        self.found.answer = answer;
        self.answer_revision = self.found.answer.as_ref().map(|_| revision);
        let keep_target =
            !(self.found.answer.is_some() && matches!(self.intent, Intent::Calculate { .. }));
        self.recompose(keep_target, cx);
        true
    }

    /// Apply pre-composed `Results` directly for `revision`. Drops any stale older revision.
    pub fn apply_results(
        &mut self,
        revision: Revision,
        results: Results,
        cx: &mut Context<Self>,
    ) -> bool {
        if revision != self.revision {
            return false;
        }
        self.answer_revision = results.answer.as_ref().map(|_| revision);
        self.apply_composed_results(results, true, cx);
        true
    }

    /// Move selection by `delta` slots without moving focus away from the text input.
    pub fn step_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.results.len();
        if len == 0 {
            return;
        }
        let next = self.selected_slot.saturating_add_signed(delta).min(len - 1);
        if next != self.selected_slot {
            self.select_slot(next, cx);
        }
    }

    /// Jump selection to the first selectable entry while keeping text input focus.
    pub fn select_first(&mut self, cx: &mut Context<Self>) {
        if !self.results.is_empty() {
            self.select_slot(0, cx);
        }
    }

    /// Jump selection to the last selectable entry while keeping text input focus.
    pub fn select_last(&mut self, cx: &mut Context<Self>) {
        let len = self.results.len();
        if len > 0 {
            self.select_slot(len - 1, cx);
        }
    }

    /// Attempt to dispatch a copy of the currently displayed instant answer only if it matches
    /// `expected_revision` and the active panel revision. Returns `false` for superseded/missing
    /// answers or if the background action queue rejected the request.
    pub fn copy_answer_for_revision(
        &mut self,
        expected_revision: Revision,
        cx: &mut Context<Self>,
    ) -> bool {
        if expected_revision != self.revision || self.answer_revision != Some(self.revision) {
            return false;
        }
        let Some(answer) = self.results.answer.clone() else {
            return false;
        };
        let copy_text = answer.copy.clone();
        let request = ActionRequest {
            revision: self.revision,
            action: ActionId::CopyAnswer,
            target: ActionTarget::Answer(answer),
        };
        if let Some(sink) = &self.on_action
            && !sink(&request)
        {
            self.status_notice = Some(l10n::text("action-dispatch-busy"));
            cx.notify();
            return false;
        }
        cx.emit(PanelEvent::Action(request));
        self.emit_answer_copy_event(self.revision, copy_text, cx);
        true
    }

    pub(super) fn on_input_edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.query_text(cx);
        let next_intent = parse(&raw, self.scope);
        let key_changed = QueryKey::of(&next_intent) != QueryKey::of(&self.intent);
        self.intent = next_intent;
        self.drawer = None;
        self.status_notice = None;
        self.sync_placeholder(window, cx);

        if key_changed {
            self.revision = self.revision.next();
            if matches!(self.intent, Intent::Browse | Intent::Contents { .. }) {
                self.found.answer = None;
                self.answer_revision = None;
            }
            // Any previously displayed answer now has `answer_revision < self.revision`
            // and is rendered as superseded so it can never be copied on Enter.
            self.recompose(false, cx);
            self.notify_query_changed(raw, cx);
        } else {
            self.recompose(true, cx);
        }
    }

    pub(super) fn activate_selected(
        &mut self,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_primary_or_secondary(secondary, window, cx);
    }

    pub(super) fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_drawer_open() {
            self.close_drawer(window, cx);
            return;
        }
        if self.preview_open_narrow {
            self.preview_open_narrow = false;
            self.focus_input(window, cx);
            cx.notify();
            return;
        }
        let has_query = !self.query_text(cx).is_empty();
        if has_query || self.scope != Scope::All {
            self.scope = Scope::All;
            self.clear_query(window, cx);
            return;
        }
        self.on_hide(cx);
        cx.emit(PanelEvent::Dismiss);
    }

    /// Validate rendered `(revision, expected_id)` before selecting or double-click activating a row.
    ///
    /// Returns `false` without activating when background updates replaced the slot or bumped
    /// the revision between render and click.
    pub fn handle_row_click(
        &mut self,
        target: super::list::RowClickTarget,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if target.revision != self.revision {
            self.focus_input(window, cx);
            return false;
        }
        let matches_live = matches!(
            self.results.slot(target.slot_index),
            Some(Slot::Item(item)) if item.id == target.target_id
        );
        if !matches_live {
            self.focus_input(window, cx);
            return false;
        }
        if target.slot_index != self.selected_slot {
            self.select_slot(target.slot_index, cx);
        }
        if click_count >= 2 {
            self.activate_selected(false, window, cx);
        }
        self.focus_input(window, cx);
        true
    }

    pub(super) fn handle_answer_click(
        &mut self,
        target: &super::instant::AnswerClickTarget,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(answer) = self.results.answer.as_ref() else {
            self.focus_input(window, cx);
            return false;
        };
        if answer.input != target.input || answer.result != target.result {
            self.focus_input(window, cx);
            return false;
        }
        if self.selected_slot != 0 {
            self.select_slot(0, cx);
        }
        if click_count >= 2 {
            if target.revision != self.revision || !self.is_answer_current() {
                self.focus_input(window, cx);
                return false;
            }
            self.activate_selected(false, window, cx);
        }
        self.focus_input(window, cx);
        true
    }

    pub(super) fn emit_answer_copy_event(
        &self,
        revision: Revision,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(sink) = &self.on_copy_answer {
            sink(revision, &text);
        }
        cx.emit(PanelEvent::CopyAnswer { revision, text });
    }

    fn recompose(&mut self, keep_target: bool, cx: &mut Context<Self>) {
        let composed = compose(&self.found, &self.intent, self.scope);
        self.apply_composed_results(composed, keep_target, cx);
    }

    fn apply_composed_results(
        &mut self,
        results: Results,
        keep_target: bool,
        cx: &mut Context<Self>,
    ) {
        let previous_target = keep_target.then(|| self.selected_target.clone()).flatten();
        let answer_superseded =
            results.answer.is_some() && self.answer_revision != Some(self.revision);
        self.results = results;
        self.entries = build_entries(&self.results, self.found.content, answer_superseded);
        self.list_state.reset(self.entries.len());

        let next_slot = previous_target
            .and_then(|id| self.results.index_of(&id))
            .unwrap_or(0);
        self.select_slot(next_slot, cx);
    }

    fn select_slot(&mut self, index: usize, cx: &mut Context<Self>) {
        let last = self.results.len().saturating_sub(1);
        let clamped = index.min(last);
        self.selected_slot = clamped;
        self.selected_target = match self.results.slot(clamped) {
            Some(Slot::Item(item)) => Some(item.id.clone()),
            Some(Slot::Answer(_)) | None => None,
        };
        if let Some(entry_ix) = entry_index_for_slot(&self.entries, clamped) {
            self.list_state.scroll_to_reveal_item(entry_ix);
        }
        self.reconcile_drawer_with_selection();
        self.sync_preview_for_selection();
        cx.notify();
    }

    pub(super) fn sync_preview_for_selection(&mut self) {
        if self.preview_target == self.selected_target {
            return;
        }
        self.preview_data = None;
        self.preview_target = self.selected_target.clone();
        self.preview_revision = self.preview_revision.next();
        let request = match self.results.slot(self.selected_slot) {
            Some(Slot::Item(item)) => PreviewRequest::Load {
                revision: self.preview_revision,
                item: Box::new(item.clone()),
            },
            Some(Slot::Answer(_)) | None => PreviewRequest::Clear {
                revision: self.preview_revision,
            },
        };
        self.emit_preview_request(request);
    }

    fn emit_preview_request(&self, request: PreviewRequest) {
        if let Some(sink) = &self.on_preview_request {
            sink(request);
        }
    }

    fn sync_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = placeholder_for_scope(self.scope);
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
        });
    }

    fn notify_query_changed(&self, raw: String, cx: &mut Context<Self>) {
        if let Some(callback) = &self.on_query {
            callback(self.revision, &raw, self.scope, &self.intent);
        }
        cx.emit(PanelEvent::QueryChanged {
            revision: self.revision,
            raw,
            scope: self.scope,
            intent: self.intent.clone(),
        });
    }
}

pub(super) fn placeholder_for_scope(scope: Scope) -> String {
    match scope {
        Scope::All => l10n::text("search-placeholder-all"),
        Scope::Files => l10n::text("search-placeholder-files"),
        Scope::Apps => l10n::text("search-placeholder-apps"),
        Scope::Content => l10n::text("search-placeholder-content"),
        Scope::Windows => l10n::text("search-placeholder-windows"),
        Scope::Actions => l10n::text("search-placeholder-actions"),
    }
}
