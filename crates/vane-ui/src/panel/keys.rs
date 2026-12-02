//! Keyboard bindings and capture handlers for the Vane search panel.
//!
//! Claims list/drawer navigation, Tab, Enter, and Escape during GPUI's capture phase so the
//! text input keeps keyboard focus at all times while keyboard shortcuts stay responsive.

use gpui_kit::component::input::{
    Enter, Escape, IndentInline, MoveDown, MoveEnd, MoveHome, MovePageDown, MovePageUp, MoveToEnd,
    MoveToStart, MoveUp, OutdentInline,
};
use gpui_kit::prelude::*;
use gpui_kit::{App, Context, Div, KeyBinding, Stateful};
use vane_core::actions::ActionId;
use vane_core::query::Scope;

use super::Panel;

/// GPUI key-context identifier installed on the root panel element.
pub const KEY_CONTEXT: &str = "VanePanel";

const PAGE_STEP: isize = 8;

gpui_kit::actions!(
    vane_panel,
    [
        ToggleActions,
        CopyPathShortcut,
        CopyFileShortcut,
        ScopeAll,
        ScopeFiles,
        ScopeApps,
        ScopeContent,
        ScopeWindows,
        ScopeActions,
        CycleTheme,
        TogglePreview,
        OpenSettings,
    ]
);

/// Register Vane panel keybindings once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-k", ToggleActions, context),
        KeyBinding::new("ctrl-shift-c", CopyPathShortcut, context),
        KeyBinding::new("ctrl-shift-f", CopyFileShortcut, context),
        KeyBinding::new("alt-1", ScopeAll, context),
        KeyBinding::new("alt-2", ScopeFiles, context),
        KeyBinding::new("alt-3", ScopeApps, context),
        KeyBinding::new("alt-4", ScopeContent, context),
        KeyBinding::new("alt-5", ScopeWindows, context),
        KeyBinding::new("alt-6", ScopeActions, context),
        KeyBinding::new("ctrl-shift-l", CycleTheme, context),
        KeyBinding::new("ctrl-p", TogglePreview, context),
        KeyBinding::new("ctrl-,", OpenSettings, context),
    ]);
}

/// Attach capture-phase navigation handlers and scope/action listeners to the root panel.
pub(super) fn attach(root: Stateful<Div>, cx: &mut Context<Panel>) -> Stateful<Div> {
    let root = attach_vertical_capture(root, cx);
    let root = attach_confirm_capture(root, cx);
    attach_scope_and_command_actions(root, cx)
}

fn attach_vertical_capture(root: Stateful<Div>, cx: &mut Context<Panel>) -> Stateful<Div> {
    root.capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.step_drawer(-1, cx);
        } else {
            this.step_selection(-1, cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.step_drawer(1, cx);
        } else {
            this.step_selection(1, cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MovePageUp, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.step_drawer(-PAGE_STEP, cx);
        } else {
            this.step_selection(-PAGE_STEP, cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MovePageDown, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.step_drawer(PAGE_STEP, cx);
        } else {
            this.step_selection(PAGE_STEP, cx);
        }
    }))
}

fn attach_confirm_capture(root: Stateful<Div>, cx: &mut Context<Panel>) -> Stateful<Div> {
    root.capture_action(cx.listener(|this, _: &MoveHome, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.select_drawer_first(cx);
        } else {
            this.select_first(cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MoveToStart, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.select_drawer_first(cx);
        } else {
            this.select_first(cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MoveEnd, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.select_drawer_last(cx);
        } else {
            this.select_last(cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &MoveToEnd, _, cx| {
        cx.stop_propagation();
        if this.is_drawer_open() {
            this.select_drawer_last(cx);
        } else {
            this.select_last(cx);
        }
    }))
    .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
        cx.stop_propagation();
        this.cycle_drawer(1, window, cx);
    }))
    .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
        cx.stop_propagation();
        this.cycle_drawer(-1, window, cx);
    }))
    .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
        cx.stop_propagation();
        this.activate_or_run_drawer(enter.shift || enter.secondary, window, cx);
    }))
    .capture_action(cx.listener(|this, _: &Escape, window, cx| {
        cx.stop_propagation();
        this.handle_escape(window, cx);
    }))
}

fn attach_scope_and_command_actions(root: Stateful<Div>, cx: &mut Context<Panel>) -> Stateful<Div> {
    root.on_action(cx.listener(|this, _: &ToggleActions, window, cx| {
        this.toggle_drawer(window, cx);
    }))
    .on_action(cx.listener(|this, _: &CopyPathShortcut, window, cx| {
        let _ = this.run_shortcut_action(ActionId::CopyPath, window, cx);
    }))
    .on_action(cx.listener(|this, _: &CopyFileShortcut, window, cx| {
        let _ = this.run_shortcut_action(ActionId::CopyFile, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeAll, window, cx| {
        this.set_scope(Scope::All, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeFiles, window, cx| {
        this.set_scope(Scope::Files, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeApps, window, cx| {
        this.set_scope(Scope::Apps, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeContent, window, cx| {
        this.set_scope(Scope::Content, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeWindows, window, cx| {
        this.set_scope(Scope::Windows, window, cx);
    }))
    .on_action(cx.listener(|this, _: &ScopeActions, window, cx| {
        this.set_scope(Scope::Actions, window, cx);
    }))
    .on_action(cx.listener(|this, _: &CycleTheme, window, cx| {
        this.cycle_theme(window, cx);
    }))
    .on_action(cx.listener(|this, _: &TogglePreview, _, cx| {
        this.toggle_preview(cx);
    }))
    .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
        this.open_settings(cx);
    }))
}
