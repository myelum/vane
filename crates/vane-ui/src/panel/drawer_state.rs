//! Action drawer state machine, stale-target guard, and shared Enter/drawer dispatch.
//!
//! Binds every open drawer strictly to `(revision, TargetId)` (or a live current-revision
//! instant answer) so background result updates can never execute an action against a
//! replaced or stale row, while keeping keyboard focus anchored on the search input.

use gpui_kit::{ClipboardItem, Context, Window};
use vane_core::actions::{
    ActionId, ActionRequest, ActionSpec, ActionTarget, actions_for_slot, is_action_valid_for_item,
    is_action_valid_for_slot, primary_action_for_slot, secondary_action_for_slot,
};
use vane_core::query::{Revision, TargetId};
use vane_core::rank::Slot;

use super::{Panel, PanelEvent};
use crate::l10n;

/// Live target identity locked when the action drawer opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DrawerBinding {
    /// Selected ranked result row identified by stable [`TargetId`].
    Item(TargetId),
    /// Current-revision instant calculator answer snapshot.
    Answer {
        /// Expression input text.
        input: String,
        /// Formatted result string.
        result: String,
    },
}

/// Active state of the open action drawer overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DrawerState {
    pub revision: Revision,
    pub binding: DrawerBinding,
    pub selected: usize,
    pub actions: Vec<ActionSpec>,
}

impl Panel {
    /// `true` when the typed action drawer overlay is currently visible.
    #[must_use]
    pub const fn is_drawer_open(&self) -> bool {
        self.drawer.is_some()
    }

    /// Highlighted action index inside the open drawer, if open.
    #[must_use]
    pub fn drawer_selected_index(&self) -> Option<usize> {
        self.drawer.as_ref().map(|drawer| drawer.selected)
    }

    /// Ordered typed actions currently shown in the open drawer (empty when closed).
    #[must_use]
    pub fn drawer_actions(&self) -> &[ActionSpec] {
        self.drawer
            .as_ref()
            .map_or(&[], |drawer| drawer.actions.as_slice())
    }

    /// Stable [`TargetId`] bound to the open drawer, or `None` when closed or bound to an answer.
    #[must_use]
    pub fn drawer_target_id(&self) -> Option<&TargetId> {
        match self.drawer.as_ref().map(|drawer| &drawer.binding) {
            Some(DrawerBinding::Item(id)) => Some(id),
            Some(DrawerBinding::Answer { .. }) | None => None,
        }
    }

    /// Open the action drawer for the currently selected live slot, binding `(revision, target)`.
    ///
    /// Returns `false` when no valid slot is selected or when an instant answer is superseded.
    pub fn open_drawer(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((binding, actions)) = self.live_drawer_binding() else {
            return false;
        };
        if actions.is_empty() {
            return false;
        }
        self.drawer = Some(DrawerState {
            revision: self.revision,
            binding,
            selected: 0,
            actions,
        });
        cx.notify();
        true
    }

    /// Close the action drawer and restore keyboard focus cleanly to the search input.
    pub fn close_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drawer.take().is_some() {
            self.focus_input(window, cx);
            cx.notify();
        }
    }

    /// Toggle the action drawer open or closed while keeping keyboard focus on the search input.
    pub fn toggle_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drawer.is_some() {
            self.close_drawer(window, cx);
        } else {
            let _ = self.open_drawer(cx);
            self.focus_input(window, cx);
        }
    }

    /// Open the drawer on `Tab`/`Shift+Tab`, or cycle its highlighted action when already open.
    pub fn cycle_drawer(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(drawer) = &mut self.drawer {
            let len = drawer.actions.len();
            if len > 0 {
                let offset = delta.rem_euclid(len as isize) as usize;
                drawer.selected = (drawer.selected + offset) % len;
                cx.notify();
            }
        } else if self.open_drawer(cx)
            && delta < 0
            && let Some(drawer) = &mut self.drawer
            && !drawer.actions.is_empty()
        {
            drawer.selected = drawer.actions.len() - 1;
            cx.notify();
        }
        self.focus_input(window, cx);
    }

    /// Move drawer selection by `delta` rows, clamped to the offered action list.
    pub fn step_drawer(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(drawer) = &mut self.drawer else {
            return;
        };
        let last = drawer.actions.len().saturating_sub(1);
        let next = drawer.selected.saturating_add_signed(delta).min(last);
        if next != drawer.selected {
            drawer.selected = next;
            cx.notify();
        }
    }

    /// Jump drawer selection to the first action.
    pub fn select_drawer_first(&mut self, cx: &mut Context<Self>) {
        if let Some(drawer) = &mut self.drawer
            && drawer.selected != 0
        {
            drawer.selected = 0;
            cx.notify();
        }
    }

    /// Jump drawer selection to the last action.
    pub fn select_drawer_last(&mut self, cx: &mut Context<Self>) {
        if let Some(drawer) = &mut self.drawer {
            let last = drawer.actions.len().saturating_sub(1);
            if drawer.selected != last {
                drawer.selected = last;
                cx.notify();
            }
        }
    }

    /// Invoke the action at `index` inside the open drawer after verifying target freshness.
    ///
    /// Dismisses cleanly and returns `false` without dispatching if the bound `(revision, target)`
    /// is stale, missing, or replaced.
    pub fn invoke_drawer_action(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(drawer) = self.drawer.take() else {
            return false;
        };
        self.focus_input(window, cx);
        if !self.drawer_binding_matches_live(&drawer) {
            cx.notify();
            return false;
        }
        let Some(spec) = drawer.actions.get(index).copied() else {
            cx.notify();
            return false;
        };
        let dispatched = self.dispatch_live_action(spec.id, index == 1, window, cx);
        cx.notify();
        dispatched
    }

    /// Dispatch `action` against `expected_target_id` only if `expected_revision` and the live
    /// selected row still match that exact stable target ID and permit `action`.
    pub fn dispatch_action_for_target(
        &mut self,
        expected_revision: Revision,
        expected_target_id: &TargetId,
        action: ActionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if expected_revision != self.revision {
            self.close_drawer(window, cx);
            return false;
        }
        let Some(slot) = self.results.slot(self.selected_slot) else {
            self.close_drawer(window, cx);
            return false;
        };
        let matches_live = matches!(
            slot,
            Slot::Item(item)
                if &item.id == expected_target_id && is_action_valid_for_item(action, item)
        );
        if !matches_live {
            self.close_drawer(window, cx);
            return false;
        }
        let primary = primary_action_for_slot(slot).map(|spec| spec.id);
        let secondary = secondary_action_for_slot(slot)
            .is_some_and(|spec| spec.id == action && primary != Some(action));
        self.drawer = None;
        self.dispatch_live_action(action, secondary, window, cx)
    }

    pub(super) fn activate_or_run_drawer(
        &mut self,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.drawer.as_ref().map(|drawer| drawer.selected) {
            let _ = self.invoke_drawer_action(index, window, cx);
        } else {
            self.dispatch_primary_or_secondary(secondary, window, cx);
        }
    }

    pub(super) fn dispatch_primary_or_secondary(
        &mut self,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.results.slot(self.selected_slot) else {
            return;
        };
        let chosen = if secondary {
            secondary_action_for_slot(slot)
        } else {
            primary_action_for_slot(slot)
        };
        if let Some(spec) = chosen {
            let _ = self.dispatch_live_action(spec.id, secondary, window, cx);
        }
    }

    pub(super) fn run_shortcut_action(
        &mut self,
        action: ActionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(slot) = self.results.slot(self.selected_slot) else {
            return false;
        };
        if !is_action_valid_for_slot(action, slot) {
            return false;
        }
        self.drawer = None;
        self.dispatch_live_action(action, false, window, cx)
    }

    /// Dismiss any open drawer whose bound `(revision, target)` no longer matches live selection.
    pub(super) fn reconcile_drawer_with_selection(&mut self) {
        if let Some(drawer) = &self.drawer
            && !self.drawer_binding_matches_live(drawer)
        {
            self.drawer = None;
        }
    }

    fn live_drawer_binding(&self) -> Option<(DrawerBinding, Vec<ActionSpec>)> {
        let slot = self.results.slot(self.selected_slot)?;
        match slot {
            Slot::Item(item) => {
                Some((DrawerBinding::Item(item.id.clone()), actions_for_slot(slot)))
            }
            Slot::Answer(answer) => {
                if !self.is_answer_current() {
                    return None;
                }
                Some((
                    DrawerBinding::Answer {
                        input: answer.input.clone(),
                        result: answer.result.clone(),
                    },
                    actions_for_slot(slot),
                ))
            }
        }
    }

    fn drawer_binding_matches_live(&self, drawer: &DrawerState) -> bool {
        if drawer.revision != self.revision {
            return false;
        }
        match (&drawer.binding, self.results.slot(self.selected_slot)) {
            (DrawerBinding::Item(id), Some(Slot::Item(item))) => &item.id == id,
            (DrawerBinding::Answer { input, result }, Some(Slot::Answer(answer))) => {
                self.is_answer_current() && &answer.input == input && &answer.result == result
            }
            _ => false,
        }
    }

    fn dispatch_live_action(
        &mut self,
        action: ActionId,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(slot) = self.results.slot(self.selected_slot) else {
            return false;
        };
        if !is_action_valid_for_slot(action, slot) {
            return false;
        }
        if matches!(slot, Slot::Answer(_)) && !self.is_answer_current() {
            return false;
        }
        let target = ActionTarget::from_slot(slot);
        let request = ActionRequest {
            revision: self.revision,
            action,
            target: target.clone(),
        };

        self.apply_local_action_feedback(&request, cx);
        if let Some(sink) = &self.on_action {
            sink(&request);
        }
        cx.emit(PanelEvent::Action(request));
        self.emit_legacy_activation_compat(action, secondary, target, cx);
        self.focus_input(window, cx);
        true
    }

    fn apply_local_action_feedback(&mut self, request: &ActionRequest, cx: &mut Context<Self>) {
        if let ActionTarget::Answer(answer) = &request.target {
            match request.action {
                ActionId::CopyAnswer => {
                    self.emit_answer_copy(request.revision, answer.copy.clone(), cx);
                }
                ActionId::CopyEquation => {
                    let eq = format!("{} = {}", answer.input, answer.result);
                    cx.write_to_clipboard(ClipboardItem::new_string(eq));
                    self.status_notice = Some(l10n::text("action-copied-equation"));
                    cx.notify();
                }
                _ => {}
            }
        } else if let Some(key) = request.action.copied_notice_l10n_key() {
            self.status_notice = Some(l10n::text(key));
            cx.notify();
        }
    }

    fn emit_legacy_activation_compat(
        &self,
        action: ActionId,
        secondary: bool,
        target: ActionTarget,
        cx: &mut Context<Self>,
    ) {
        let ActionTarget::Item { id, target, .. } = target else {
            return;
        };
        let is_legacy_activate = matches!(
            action,
            ActionId::Open
                | ActionId::Launch
                | ActionId::SwitchWindow
                | ActionId::RunCommand
                | ActionId::RevealInFolder
        );
        if !is_legacy_activate {
            return;
        }
        let is_secondary = secondary || action == ActionId::RevealInFolder;
        if let Some(sink) = &self.on_activate {
            sink(self.revision, &id, &target, is_secondary);
        }
        cx.emit(PanelEvent::ActivateItem {
            revision: self.revision,
            id,
            target,
            secondary: is_secondary,
        });
    }
}
