//! Resident GPUI window bridge, monitor-centering geometry, hotkey fallback policy,
//! and non-blocking summon/dismiss controller for Vane.
//!
//! Keeps all GPUI windowing inside `vane-ui` behind a narrow host trait (`WindowHost`) so
//! `vane-app` never imports `gpui-kit` directly. Every summon path operation is strictly O(1)
//! with zero file I/O, zero blocking receives, and zero blocking locks.

#[path = "summon_policy.rs"]
mod policy;

#[cfg(test)]
#[path = "summon_tests.rs"]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use async_channel::{Receiver, Sender};
use gpui_kit::{
    AnyWindowHandle, App, AppContext, AsyncApp, Bounds, Entity, Window, WindowBounds,
    WindowDecorations, WindowKind, WindowOptions, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use vane_core::query::Revision;
use vane_core::rank::Found;

pub use policy::{
    BASE_DPI, FALLBACK_HOTKEY_LABEL, HotkeyAttempt, HotkeyChoice, HotkeyRegistration,
    MonitorWorkArea, NativeWindowHandle, PREFERRED_HOTKEY_LABEL, RectPx, center_on_monitor,
    hotkey_notice, resolve_hotkey_registration,
};

use crate::l10n;
use crate::panel::{
    ActionCallback, ActivateItemCallback, CopyAnswerCallback, Panel, PanelConfig, PanelEvent,
    PanelStatus, PreviewReply, PreviewRequestCallback, QueryCallback,
};
use crate::theme::{Appearance, SystemAccessibility, metrics, prepare_theme};
use crate::workbench::{
    WorkbenchCommandCallback, WorkbenchSnapshot, WorkbenchUpdate, WorkbenchWindowCallback,
    WorkbenchWindowSlot,
};

const COMMAND_CHANNEL_CAPACITY: usize = 16;
const UPDATE_CHANNEL_CAPACITY: usize = 32;

/// Result of attempting to show and bring the resident launcher window to foreground focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusOutcome {
    /// Window became visible and holds foreground focus.
    Focused,
    /// Window became visible, but the OS denied foreground activation.
    Denied,
}

/// Platform host capability bridge owned by `vane-app` (or a fake in headless tests).
///
/// Every method called during summon (`invoking_monitor`, `show_and_focus`, `hide`,
/// `is_visible_and_focused`) MUST execute in O(1) with zero file I/O, zero blocking receive,
/// and zero blocking lock.
pub trait WindowHost: Send + Sync + 'static {
    /// Probe OS accessibility and compositor backdrop support (called at startup, off summon path).
    fn system_accessibility(&self) -> SystemAccessibility;

    /// Apply one-time native window attributes (such as DWM rounded corners on Windows).
    fn configure_window(&self, handle: NativeWindowHandle);

    /// Query the invoking monitor's usable work area and DPI (cursor or active monitor).
    fn invoking_monitor(&self) -> Option<MonitorWorkArea>;

    /// Position (when `target` is `Some`), reveal, and focus `handle`.
    fn show_and_focus(&self, handle: NativeWindowHandle, target: Option<RectPx>) -> FocusOutcome;

    /// Hide `handle` without destroying the pre-created resident window.
    fn hide(&self, handle: NativeWindowHandle);

    /// Return `true` when `handle` is currently visible and holds foreground focus.
    fn is_visible_and_focused(&self, handle: NativeWindowHandle) -> bool;

    /// Whether the resident window should be pre-created hidden without flashing the taskbar.
    fn starts_hidden(&self) -> bool {
        true
    }
}

/// Non-blocking host command delivered to the resident UI controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    /// Toggle launcher visibility from a global shortcut press, stamped at OS receipt time.
    ToggleSummon {
        /// Monotonic timestamp captured immediately upon OS hotkey receipt.
        received_at: Instant,
    },
    /// Show and focus the launcher unconditionally, stamped at OS wake receipt time.
    Summon {
        /// Monotonic timestamp captured upon wake receipt.
        received_at: Instant,
    },
    /// Hide the launcher window.
    Dismiss,
    /// Open or bring Vane's Settings Workbench window to the foreground.
    OpenWorkbench,
    /// Apply updated theme, backdrop, or reduced-motion preferences live.
    AppearanceChanged(Appearance),
    /// Push a live settings, hotkey rebind, or index status update to the Workbench window.
    Workbench(WorkbenchUpdate),
    /// Report resolved global shortcut registration state (surfaces conflict fallback notices).
    HotkeyStatus(HotkeyRegistration),
    /// Refresh OS accessibility flags probed off the summon path.
    AccessibilityChanged(SystemAccessibility),
    /// Shut down the resident application cleanly.
    Quit,
}

/// Non-blocking receiver paired with [`HostCommander`].
pub type HostCommandReceiver = Receiver<HostCommand>;

/// Non-blocking receiver paired with [`PanelUpdater`].
pub type PanelUpdateReceiver = Receiver<PanelUpdate>;

/// Cloneable non-blocking sender for delivering [`HostCommand`] signals to the UI thread.
#[derive(Clone)]
pub struct HostCommander {
    tx: Sender<HostCommand>,
}

impl HostCommander {
    /// Create a connected `(HostCommander, Receiver<HostCommand>)` pair (for tests/wiring).
    #[must_use]
    pub fn channel(capacity: usize) -> (Self, Receiver<HostCommand>) {
        let (tx, rx) = async_channel::bounded(capacity.max(1));
        (Self { tx }, rx)
    }

    /// Enqueue `command` without ever blocking the caller thread. Returns `false` if full/closed.
    pub fn try_send(&self, command: HostCommand) -> bool {
        self.tx.try_send(command).is_ok()
    }
}

/// Non-blocking search/status update delivered from background coordinators to the panel.
#[derive(Debug, Clone)]
pub enum PanelUpdate {
    /// Apply the unscoped search rows for `revision` (stale older revisions are dropped).
    ///
    /// The panel composes the visible groups for its active scope and derives the scope-tab
    /// counters from the same rows, so one update keeps list and counters consistent.
    Found {
        /// Search revision produced by the coordinator.
        revision: Revision,
        /// Unscoped ranked rows and optional instant answer.
        found: Found,
    },
    /// Update the header status pill.
    Status(PanelStatus),
    /// Show a localized status notice in the footer.
    Notice(String),
    /// Apply an async preview reply if its `(revision, target_id)` still matches selection.
    Preview(PreviewReply),
}

/// Cloneable non-blocking sender for delivering [`PanelUpdate`] payloads to the UI thread.
#[derive(Clone)]
pub struct PanelUpdater {
    tx: Sender<PanelUpdate>,
}

impl PanelUpdater {
    /// Create a connected `(PanelUpdater, Receiver<PanelUpdate>)` pair (for tests/wiring).
    #[must_use]
    pub fn channel(capacity: usize) -> (Self, Receiver<PanelUpdate>) {
        let (tx, rx) = async_channel::bounded(capacity.max(1));
        (Self { tx }, rx)
    }

    /// Enqueue `update` without blocking. Returns `false` if the bounded queue is full or closed.
    pub fn try_send(&self, update: PanelUpdate) -> bool {
        self.tx.try_send(update).is_ok()
    }
}

/// Callback invoked once the pre-created resident window is ready for host wiring.
pub type ReadyCallback = Box<dyn FnOnce(HostCommander, PanelUpdater, NativeWindowHandle)>;

/// Complete configuration for launching Vane's resident GPUI window through `vane-ui`.
pub struct ResidentConfig {
    /// Platform window host implementation (Win32 on Windows, fallback elsewhere).
    pub host: Arc<dyn WindowHost>,
    /// Initial user and OS accessibility appearance configuration.
    pub appearance: Appearance,
    /// Initial header status pill state.
    pub status: PanelStatus,
    /// Optional query callback forwarding edits to background coordinators.
    pub on_query: Option<QueryCallback>,
    /// Optional callback invoked when a current instant answer is copied.
    pub on_copy_answer: Option<CopyAnswerCallback>,
    /// Optional callback invoked when a ranked result row is activated.
    pub on_activate: Option<ActivateItemCallback>,
    /// Optional shared callback invoked for every typed Enter, shortcut, or drawer action.
    pub on_action: Option<ActionCallback>,
    /// Optional callback invoked when selection changes or the panel hides for async preview loads.
    pub on_preview_request: Option<PreviewRequestCallback>,
    /// Initial state snapshot used when opening the Settings Workbench window.
    pub workbench_initial: Option<WorkbenchSnapshot>,
    /// Optional callback forwarding Settings Workbench commands to `vane-app`.
    pub on_workbench_command: Option<WorkbenchCommandCallback>,
    /// Optional UI-thread hook receiving the native handle of each newly opened Workbench window.
    pub on_workbench_window: Option<WorkbenchWindowCallback>,
    /// Optional non-blocking callback invoked whenever the launcher hides (e.g. to release index pipe).
    pub on_hide: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional non-blocking callback invoked on every summon (hotkey, wake, tray) so workers can
    /// refresh slow-changing catalogs off the UI thread.
    pub on_summon: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional hook run after the hidden window is created to attach OS hotkeys/workers.
    pub on_ready: Option<ReadyCallback>,
}

/// Build GPUI `WindowOptions` for Vane's pre-created frameless popup window.
#[must_use]
pub fn resident_window_options(
    appearance: Appearance,
    starts_hidden: bool,
    cx: &App,
) -> WindowOptions {
    let bounds = Bounds::centered(None, size(metrics::WIDTH, metrics::HEIGHT), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: !starts_hidden,
        show: !starts_hidden,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: appearance.window_background(),
        window_decorations: Some(WindowDecorations::Server),
        app_id: Some("vane".to_owned()),
        ..WindowOptions::default()
    }
}

/// Resident summon/dismiss state machine coordinating `Panel` and `WindowHost`.
pub struct SummonController {
    handle: NativeWindowHandle,
    host: Arc<dyn WindowHost>,
    visible: bool,
    summon_count: u64,
    last_focus_outcome: Option<FocusOutcome>,
    last_target_rect: Option<RectPx>,
    hotkey_status: Option<HotkeyRegistration>,
    on_hide: Option<Arc<dyn Fn() + Send + Sync>>,
    on_summon: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SummonController {
    /// Create a controller bound to `handle` and `host`, starting hidden when `host.starts_hidden()`.
    #[must_use]
    pub fn new(handle: NativeWindowHandle, host: Arc<dyn WindowHost>) -> Self {
        Self::with_on_hide(handle, host, None)
    }

    /// Create a controller with an optional non-blocking callback invoked whenever the window hides.
    #[must_use]
    pub fn with_on_hide(
        handle: NativeWindowHandle,
        host: Arc<dyn WindowHost>,
        on_hide: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let starts_hidden = host.starts_hidden();
        Self {
            handle,
            host,
            visible: !starts_hidden,
            summon_count: 0,
            last_focus_outcome: None,
            last_target_rect: None,
            hotkey_status: None,
            on_hide,
            on_summon: None,
        }
    }

    /// Install (or clear) the non-blocking callback invoked on every summon transition.
    pub fn set_on_summon(&mut self, on_summon: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.on_summon = on_summon;
    }

    /// `true` while the resident window is currently shown.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Total number of completed summon transitions.
    #[must_use]
    pub const fn summon_count(&self) -> u64 {
        self.summon_count
    }

    /// Most recent native focus outcome returned by `WindowHost::show_and_focus`.
    #[must_use]
    pub const fn last_focus_outcome(&self) -> Option<FocusOutcome> {
        self.last_focus_outcome
    }

    /// Most recent physical-pixel target rectangle passed to `WindowHost::show_and_focus`.
    #[must_use]
    pub const fn last_target_rect(&self) -> Option<RectPx> {
        self.last_target_rect
    }

    /// Most recently reported global shortcut registration state.
    #[must_use]
    pub const fn hotkey_status(&self) -> Option<HotkeyRegistration> {
        self.hotkey_status
    }

    /// Process one [`HostCommand`] on the UI thread in O(1) time without I/O or blocking locks.
    pub fn handle_command(
        &mut self,
        command: HostCommand,
        window: &mut Window,
        panel: &Entity<Panel>,
        cx: &mut App,
    ) {
        match command {
            HostCommand::ToggleSummon { received_at } => {
                if self.visible && self.host.is_visible_and_focused(self.handle) {
                    panel.update(cx, |panel, cx| panel.on_hide(cx));
                    self.dismiss_immediate();
                } else {
                    self.summon(received_at, window, panel, cx);
                }
            }
            HostCommand::Summon { received_at } => {
                self.summon(received_at, window, panel, cx);
            }
            HostCommand::Dismiss | HostCommand::OpenWorkbench => {
                panel.update(cx, |panel, cx| panel.on_hide(cx));
                self.dismiss_immediate();
            }
            HostCommand::AppearanceChanged(appearance) => {
                panel.update(cx, |panel, cx| {
                    panel.set_appearance(appearance, window, cx);
                });
            }
            HostCommand::Workbench(_) => {}
            HostCommand::HotkeyStatus(registration) => {
                self.hotkey_status = Some(registration);
                if let Some(notice) = hotkey_notice(&registration) {
                    panel.update(cx, |panel, cx| panel.show_notice(notice, cx));
                }
            }
            HostCommand::AccessibilityChanged(accessibility) => {
                panel.update(cx, |panel, cx| {
                    panel.set_accessibility(accessibility, window, cx);
                });
            }
            HostCommand::Quit => cx.quit(),
        }
    }

    /// Handle a panel dismiss request (`Esc` or blur), deferring native `hide` until GPUI is idle.
    pub fn schedule_dismiss(&mut self, cx: &mut App) {
        if !self.visible {
            return;
        }
        self.visible = false;
        if let Some(cb) = &self.on_hide {
            cb();
        }
        let host = Arc::clone(&self.host);
        let handle = self.handle;
        let seq = self.summon_count;
        cx.foreground_executor()
            .spawn(async move {
                host.hide(handle);
                tracing::debug!(
                    target: "vane::telemetry",
                    summon_seq = seq,
                    "summon_dismissed"
                );
            })
            .detach();
    }

    /// Hide immediately when triggered outside an active GPUI view update cycle.
    pub fn dismiss_immediate(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        if let Some(cb) = &self.on_hide {
            cb();
        }
        self.host.hide(self.handle);
        tracing::debug!(
            target: "vane::telemetry",
            summon_seq = self.summon_count,
            "summon_dismissed"
        );
    }

    /// Summon the launcher on the invoking monitor, focus input immediately, and stamp first frame.
    fn summon(
        &mut self,
        received_at: Instant,
        window: &mut Window,
        panel: &Entity<Panel>,
        cx: &mut App,
    ) {
        let target = self.host.invoking_monitor().map(|monitor| {
            center_on_monitor(
                monitor,
                f32::from(metrics::WIDTH),
                f32::from(metrics::HEIGHT),
            )
        });
        if let Some(on_summon) = &self.on_summon {
            on_summon();
        }
        panel.update(cx, |panel, cx| panel.prepare_summon(window, cx));
        let outcome = self.host.show_and_focus(self.handle, target);
        self.visible = true;
        self.summon_count = self.summon_count.wrapping_add(1);
        self.last_focus_outcome = Some(outcome);
        self.last_target_rect = target;

        if outcome == FocusOutcome::Denied {
            let notice = l10n::text("focus-denied");
            panel.update(cx, |panel, cx| panel.show_notice(notice, cx));
        }

        let seq = self.summon_count;
        let focus_granted = outcome == FocusOutcome::Focused;
        let kind = if seq == 1 { "cold" } else { "warm" };
        window.on_next_frame(move |_, _| {
            let elapsed_us = received_at.elapsed().as_micros();
            tracing::info!(
                target: "vane::telemetry",
                summon_seq = seq,
                kind,
                hotkey_to_present_us = elapsed_us,
                focus_granted,
                "summon_presented"
            );
        });
    }
}

/// Extract the native platform handle (`HWND` on Windows) from GPUI's `Window`.
#[must_use]
pub fn extract_native_handle(window: &Window) -> Option<NativeWindowHandle> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(NativeWindowHandle(handle.hwnd.get() as usize)),
        _ => None,
    }
}

/// Launch Vane's GPUI application loop with one pre-created hidden frameless resident window.
pub fn run_resident(config: ResidentConfig) {
    let mut config = Some(config);
    gpui_kit::application()
        .with_assets(crate::default_assets())
        .run(move |cx| {
            if let Some(cfg) = config.take() {
                boot_resident(cfg, cx);
            }
        });
}

fn boot_resident(config: ResidentConfig, cx: &mut App) {
    gpui_kit::init(cx);
    crate::panel::init(cx);
    prepare_theme(config.appearance, cx);

    let starts_hidden = config.host.starts_hidden();
    let options = resident_window_options(config.appearance, starts_hidden, cx);
    let mut workbench = WorkbenchWindowSlot::new(
        config.workbench_initial.unwrap_or(WorkbenchSnapshot {
            appearance: config.appearance,
            ..WorkbenchSnapshot::default()
        }),
        config.on_workbench_command,
    );
    workbench.set_on_window_opened(config.on_workbench_window);
    let workbench_slot = Rc::new(RefCell::new(workbench));
    let panel_config = PanelConfig {
        appearance: config.appearance,
        status: config.status,
        on_query: config.on_query,
        on_copy_answer: config.on_copy_answer,
        on_activate: config.on_activate,
        on_action: config.on_action,
        on_preview_request: config.on_preview_request,
        on_open_settings: None,
    };

    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            let mut panel = Panel::new(panel_config, window, cx);
            panel.observe_blur_dismiss(window, cx);
            panel
        })
    });

    let (window, panel) = match opened {
        Ok(pair) => pair,
        Err(error) => {
            tracing::error!(%error, "could not open Vane resident window");
            cx.quit();
            return;
        }
    };

    wire_resident_channels(
        ResidentWireArgs {
            window,
            panel,
            host: config.host,
            workbench: workbench_slot,
            on_hide: config.on_hide,
            on_summon: config.on_summon,
            on_ready: config.on_ready,
        },
        cx,
    );
}

struct ResidentWireArgs {
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    host: Arc<dyn WindowHost>,
    workbench: Rc<RefCell<WorkbenchWindowSlot>>,
    on_hide: Option<Arc<dyn Fn() + Send + Sync>>,
    on_summon: Option<Arc<dyn Fn() + Send + Sync>>,
    on_ready: Option<ReadyCallback>,
}

fn wire_resident_channels(args: ResidentWireArgs, cx: &mut App) {
    let ResidentWireArgs {
        window,
        panel,
        host,
        workbench,
        on_hide,
        on_summon,
        on_ready,
    } = args;
    let native = window
        .update(cx, |_, window, _| extract_native_handle(window))
        .ok()
        .flatten()
        .unwrap_or(NativeWindowHandle(0));
    if native.0 != 0 {
        host.configure_window(native);
    }

    let controller = Rc::new(RefCell::new(SummonController::with_on_hide(
        native,
        Arc::clone(&host),
        on_hide,
    )));
    controller.borrow_mut().set_on_summon(on_summon);
    let dismiss_controller = Rc::clone(&controller);
    let open_workbench = Rc::clone(&workbench);
    cx.subscribe(&panel, move |panel, event: &PanelEvent, cx| match event {
        PanelEvent::Dismiss => dismiss_controller.borrow_mut().schedule_dismiss(cx),
        PanelEvent::OpenSettings => {
            panel.update(cx, |panel, cx| panel.on_hide(cx));
            dismiss_controller.borrow_mut().schedule_dismiss(cx);
            open_workbench.borrow_mut().open_or_focus(cx);
        }
        _ => {}
    })
    .detach();

    let (commander, cmd_rx) = HostCommander::channel(COMMAND_CHANNEL_CAPACITY);
    let (updater, upd_rx) = PanelUpdater::channel(UPDATE_CHANNEL_CAPACITY);
    spawn_command_loop(window, panel.clone(), controller, workbench, cmd_rx, cx);
    spawn_update_loop(window, panel, upd_rx, cx);

    if let Some(ready) = on_ready {
        ready(commander, updater, native);
    }
}

fn spawn_command_loop(
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    controller: Rc<RefCell<SummonController>>,
    workbench: Rc<RefCell<WorkbenchWindowSlot>>,
    rx: Receiver<HostCommand>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Ok(command) = rx.recv().await {
            let res = window.update(cx, |_, window, cx| {
                dispatch_host_command(command, window, &panel, &controller, &workbench, cx);
            });
            if res.is_err() {
                break;
            }
        }
    })
    .detach();
}

fn dispatch_host_command(
    command: HostCommand,
    window: &mut Window,
    panel: &Entity<Panel>,
    controller: &Rc<RefCell<SummonController>>,
    workbench: &Rc<RefCell<WorkbenchWindowSlot>>,
    cx: &mut App,
) {
    match command {
        HostCommand::OpenWorkbench => {
            controller
                .borrow_mut()
                .handle_command(HostCommand::OpenWorkbench, window, panel, cx);
            workbench.borrow_mut().open_or_focus(cx);
        }
        HostCommand::AppearanceChanged(appearance) => {
            controller.borrow_mut().handle_command(
                HostCommand::AppearanceChanged(appearance),
                window,
                panel,
                cx,
            );
            workbench.borrow_mut().update_appearance(appearance, cx);
        }
        HostCommand::AccessibilityChanged(accessibility) => {
            controller.borrow_mut().handle_command(
                HostCommand::AccessibilityChanged(accessibility),
                window,
                panel,
                cx,
            );
            workbench
                .borrow_mut()
                .update_accessibility(accessibility, cx);
        }
        HostCommand::Workbench(update) => {
            workbench.borrow_mut().apply_update(update, cx);
        }
        other => {
            controller
                .borrow_mut()
                .handle_command(other, window, panel, cx);
        }
    }
}

fn spawn_update_loop(
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    rx: Receiver<PanelUpdate>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Ok(update) = rx.recv().await {
            let res = window.update(cx, |_, _, cx| apply_panel_update(&panel, update, cx));
            if res.is_err() {
                break;
            }
        }
    })
    .detach();
}

pub(crate) fn apply_panel_update(panel: &Entity<Panel>, update: PanelUpdate, cx: &mut App) {
    panel.update(cx, |panel, cx| match update {
        PanelUpdate::Found { revision, found } => {
            let _ = panel.apply_found(revision, found, cx);
        }
        PanelUpdate::Status(status) => panel.set_status(status, cx),
        PanelUpdate::Notice(notice) => panel.show_notice(notice, cx),
        PanelUpdate::Preview(reply) => {
            let _ = panel.apply_preview(reply, cx);
        }
    });
}
