//! Resident GPUI window bridge, monitor-centering geometry, hotkey fallback policy,
//! and non-blocking summon/dismiss controller for Vane.
//!
//! Keeps all GPUI windowing inside `vane-ui` behind a narrow host trait (`WindowHost`) so
//! `vane-app` never imports `gpui-kit` directly. Every summon path operation is strictly O(1)
//! with zero file I/O, zero blocking receives, and zero blocking locks.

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
use vane_core::rank::Results;

use crate::l10n;
use crate::panel::{
    ActionCallback, ActivateItemCallback, CopyAnswerCallback, Panel, PanelConfig, PanelEvent,
    PanelStatus, PreviewReply, PreviewRequestCallback, QueryCallback,
};
use crate::theme::{Appearance, SystemAccessibility, metrics, prepare_theme};
use crate::workbench::{
    WorkbenchCommandCallback, WorkbenchSnapshot, WorkbenchUpdate, WorkbenchWindowSlot,
};

/// Standard Windows baseline DPI (100% display scale).
pub const BASE_DPI: u32 = 96;
/// Preferred global summon shortcut label (`Alt+Space`).
pub const PREFERRED_HOTKEY_LABEL: &str = "Alt+Space";
/// Fallback global summon shortcut label (`Ctrl+Alt+Space`).
pub const FALLBACK_HOTKEY_LABEL: &str = "Ctrl+Alt+Space";

const COMMAND_CHANNEL_CAPACITY: usize = 16;
const UPDATE_CHANNEL_CAPACITY: usize = 32;

/// Opaque native platform window handle (`HWND` on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeWindowHandle(pub usize);

/// Physical-pixel screen rectangle in virtual desktop coordinates (may be negative on left monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectPx {
    /// Left edge in physical pixels.
    pub x: i32,
    /// Top edge in physical pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: i32,
    /// Height in physical pixels.
    pub height: i32,
}

/// Work area and effective DPI of the invoking monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorWorkArea {
    /// Usable monitor rectangle excluding taskbar and docked appbars, in physical pixels.
    pub work_area: RectPx,
    /// Effective monitor DPI (`96` = 100%, `144` = 150%, `192` = 200%).
    pub dpi: u32,
}

/// Center a logical `width x height` window inside `monitor`'s work area using DPI scaling.
///
/// Scales logical pixels by `monitor.dpi / 96.0`, clamps window dimensions so they never
/// exceed the monitor work area, and handles negative multi-monitor coordinates safely.
#[must_use]
pub fn center_on_monitor(
    monitor: MonitorWorkArea,
    logical_width: f32,
    logical_height: f32,
) -> RectPx {
    let dpi = monitor.dpi.max(BASE_DPI / 2) as f64;
    let scale = dpi / f64::from(BASE_DPI);
    let area = monitor.work_area;
    let max_w = area.width.max(1);
    let max_h = area.height.max(1);

    let desired_w = (f64::from(logical_width.max(1.0)) * scale).round() as i64;
    let desired_h = (f64::from(logical_height.max(1.0)) * scale).round() as i64;

    let width = desired_w.clamp(1, i64::from(max_w)) as i32;
    let height = desired_h.clamp(1, i64::from(max_h)) as i32;

    let x = i64::from(area.x) + (i64::from(max_w) - i64::from(width)) / 2;
    let y = i64::from(area.y) + (i64::from(max_h) - i64::from(height)) / 2;

    RectPx {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width,
        height,
    }
}

/// Global summon shortcut slot evaluated during registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyChoice {
    /// Default shortcut (`Alt+Space`).
    Primary,
    /// Conflict fallback shortcut (`Ctrl+Alt+Space`).
    Fallback,
}

impl HotkeyChoice {
    /// Human-readable shortcut chord label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Primary => PREFERRED_HOTKEY_LABEL,
            Self::Fallback => FALLBACK_HOTKEY_LABEL,
        }
    }
}

/// Raw outcome of one OS global hotkey registration attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAttempt {
    /// Operating system registered the shortcut cleanly.
    Registered,
    /// Another application already holds the shortcut (`ERROR_HOTKEY_ALREADY_REGISTERED`).
    AlreadyRegistered,
    /// Registration failed with another OS error code.
    Failed(u32),
}

/// Final resolved global shortcut registration state surfaced to the launcher UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyRegistration {
    /// Requested shortcut registered without conflict.
    Registered(HotkeyChoice),
    /// Primary shortcut conflicted with another app; fallback shortcut registered instead.
    ConflictFallback {
        /// Preferred shortcut that was already held.
        preferred: &'static str,
        /// Active fallback shortcut registered in its place.
        active: &'static str,
    },
    /// Neither primary nor fallback shortcut could be registered.
    Unavailable,
}

/// Attempt primary `Alt+Space` first, falling back to `Ctrl+Alt+Space` on conflict or failure.
pub fn resolve_hotkey_registration<F>(mut try_register: F) -> HotkeyRegistration
where
    F: FnMut(HotkeyChoice) -> HotkeyAttempt,
{
    match try_register(HotkeyChoice::Primary) {
        HotkeyAttempt::Registered => HotkeyRegistration::Registered(HotkeyChoice::Primary),
        HotkeyAttempt::AlreadyRegistered => match try_register(HotkeyChoice::Fallback) {
            HotkeyAttempt::Registered => HotkeyRegistration::ConflictFallback {
                preferred: PREFERRED_HOTKEY_LABEL,
                active: FALLBACK_HOTKEY_LABEL,
            },
            HotkeyAttempt::AlreadyRegistered | HotkeyAttempt::Failed(_) => {
                HotkeyRegistration::Unavailable
            }
        },
        HotkeyAttempt::Failed(_) => match try_register(HotkeyChoice::Fallback) {
            HotkeyAttempt::Registered => HotkeyRegistration::Registered(HotkeyChoice::Fallback),
            HotkeyAttempt::AlreadyRegistered | HotkeyAttempt::Failed(_) => {
                HotkeyRegistration::Unavailable
            }
        },
    }
}

/// Format a localized footer notice for a hotkey conflict or unavailability, if applicable.
#[must_use]
pub fn hotkey_notice(registration: &HotkeyRegistration) -> Option<String> {
    match registration {
        HotkeyRegistration::Registered(HotkeyChoice::Primary) => None,
        HotkeyRegistration::Registered(HotkeyChoice::Fallback) => Some(l10n::format(
            "hotkey-fallback",
            &[("shortcut", FALLBACK_HOTKEY_LABEL)],
        )),
        HotkeyRegistration::ConflictFallback { active, .. } => {
            Some(l10n::format("hotkey-fallback", &[("shortcut", active)]))
        }
        HotkeyRegistration::Unavailable => Some(l10n::text("hotkey-unavailable")),
    }
}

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

/// Cloneable non-blocking sender for delivering [`HostCommand`] signals to the UI thread.
#[derive(Clone)]
pub struct HostCommander {
    tx: Sender<HostCommand>,
}

impl HostCommander {
    /// Enqueue `command` without ever blocking the caller thread. Returns `false` if full/closed.
    pub fn try_send(&self, command: HostCommand) -> bool {
        self.tx.try_send(command).is_ok()
    }
}

/// Non-blocking search/status update delivered from background coordinators to the panel.
#[derive(Debug, Clone)]
pub enum PanelUpdate {
    /// Apply pre-composed search results for `revision` (stale older revisions are dropped).
    Results {
        /// Search revision produced by the coordinator.
        revision: Revision,
        /// Composed display groups and optional instant answer.
        results: Results,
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
}

impl SummonController {
    /// Create a controller bound to `handle` and `host`, starting hidden when `host.starts_hidden()`.
    #[must_use]
    pub fn new(handle: NativeWindowHandle, host: Arc<dyn WindowHost>) -> Self {
        let starts_hidden = host.starts_hidden();
        Self {
            handle,
            host,
            visible: !starts_hidden,
            summon_count: 0,
            last_focus_outcome: None,
            last_target_rect: None,
            hotkey_status: None,
        }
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
            HostCommand::Dismiss => {
                panel.update(cx, |panel, cx| panel.on_hide(cx));
                self.dismiss_immediate();
            }
            HostCommand::OpenWorkbench => {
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
    let workbench_slot = Rc::new(RefCell::new(WorkbenchWindowSlot::new(
        config.workbench_initial.unwrap_or(WorkbenchSnapshot {
            appearance: config.appearance,
            ..WorkbenchSnapshot::default()
        }),
        config.on_workbench_command,
    )));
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
        window,
        panel,
        config.host,
        workbench_slot,
        config.on_ready,
        cx,
    );
}

fn wire_resident_channels(
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    host: Arc<dyn WindowHost>,
    workbench: Rc<RefCell<WorkbenchWindowSlot>>,
    on_ready: Option<ReadyCallback>,
    cx: &mut App,
) {
    let native = window
        .update(cx, |_, window, _| extract_native_handle(window))
        .ok()
        .flatten()
        .unwrap_or(NativeWindowHandle(0));
    if native.0 != 0 {
        host.configure_window(native);
    }

    let controller = Rc::new(RefCell::new(SummonController::new(
        native,
        Arc::clone(&host),
    )));
    let dismiss_controller = Rc::clone(&controller);
    let open_workbench = Rc::clone(&workbench);
    cx.subscribe(&panel, move |_, event: &PanelEvent, cx| match event {
        PanelEvent::Dismiss => dismiss_controller.borrow_mut().schedule_dismiss(cx),
        PanelEvent::OpenSettings => {
            dismiss_controller.borrow_mut().schedule_dismiss(cx);
            open_workbench.borrow_mut().open_or_focus(cx);
        }
        _ => {}
    })
    .detach();

    let (cmd_tx, cmd_rx) = async_channel::bounded(COMMAND_CHANNEL_CAPACITY);
    let (upd_tx, upd_rx) = async_channel::bounded(UPDATE_CHANNEL_CAPACITY);
    spawn_command_loop(window, panel.clone(), controller, workbench, cmd_rx, cx);
    spawn_update_loop(window, panel, upd_rx, cx);

    if let Some(ready) = on_ready {
        ready(
            HostCommander { tx: cmd_tx },
            PanelUpdater { tx: upd_tx },
            native,
        );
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

fn apply_panel_update(panel: &Entity<Panel>, update: PanelUpdate, cx: &mut App) {
    panel.update(cx, |panel, cx| match update {
        PanelUpdate::Results { revision, results } => {
            let _ = panel.apply_results(revision, results, cx);
        }
        PanelUpdate::Status(status) => panel.set_status(status, cx),
        PanelUpdate::Notice(notice) => panel.show_notice(notice, cx),
        PanelUpdate::Preview(reply) => {
            let _ = panel.apply_preview(reply, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        AnyWindowHandle, App, AppContext, Entity, TestAppContext, VisualTestContext, Window,
        WindowBackgroundAppearance,
    };

    use super::{
        BASE_DPI, FALLBACK_HOTKEY_LABEL, FocusOutcome, HostCommand, HotkeyAttempt, HotkeyChoice,
        HotkeyRegistration, MonitorWorkArea, NativeWindowHandle, PREFERRED_HOTKEY_LABEL, RectPx,
        SummonController, WindowHost, center_on_monitor, hotkey_notice, resident_window_options,
        resolve_hotkey_registration,
    };
    use crate::l10n;
    use crate::panel::{self, Panel, PanelConfig, PanelEvent, PanelStatus};
    use crate::theme::{
        Appearance, BackdropPreference, SystemAccessibility, ThemeChoice, VaneTheme, motion,
        prepare_theme,
    };

    #[derive(Debug, Default)]
    struct FakeHostState {
        configured: Vec<NativeWindowHandle>,
        shows: Vec<(NativeWindowHandle, Option<RectPx>)>,
        hides: Vec<NativeWindowHandle>,
        visible_and_focused: bool,
        next_focus_outcome: Option<FocusOutcome>,
        monitor: Option<MonitorWorkArea>,
        accessibility: SystemAccessibility,
    }

    struct FakeWindowHost {
        state: Mutex<FakeHostState>,
    }

    impl FakeWindowHost {
        fn new(accessibility: SystemAccessibility, monitor: MonitorWorkArea) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeHostState {
                    monitor: Some(monitor),
                    accessibility,
                    ..FakeHostState::default()
                }),
            })
        }

        fn set_focus_outcome(&self, outcome: FocusOutcome) {
            self.state
                .lock()
                .expect("fake host lock")
                .next_focus_outcome = Some(outcome);
        }

        fn set_monitor(&self, monitor: MonitorWorkArea) {
            self.state.lock().expect("fake host lock").monitor = Some(monitor);
        }

        fn shows(&self) -> Vec<(NativeWindowHandle, Option<RectPx>)> {
            self.state.lock().expect("fake host lock").shows.clone()
        }

        fn hides(&self) -> Vec<NativeWindowHandle> {
            self.state.lock().expect("fake host lock").hides.clone()
        }
    }

    impl WindowHost for FakeWindowHost {
        fn system_accessibility(&self) -> SystemAccessibility {
            self.state.lock().expect("fake host lock").accessibility
        }

        fn configure_window(&self, handle: NativeWindowHandle) {
            self.state
                .lock()
                .expect("fake host lock")
                .configured
                .push(handle);
        }

        fn invoking_monitor(&self) -> Option<MonitorWorkArea> {
            self.state.lock().expect("fake host lock").monitor
        }

        fn show_and_focus(
            &self,
            handle: NativeWindowHandle,
            target: Option<RectPx>,
        ) -> FocusOutcome {
            let mut state = self.state.lock().expect("fake host lock");
            let outcome = state.next_focus_outcome.unwrap_or(FocusOutcome::Focused);
            state.shows.push((handle, target));
            state.visible_and_focused = outcome == FocusOutcome::Focused;
            outcome
        }

        fn hide(&self, handle: NativeWindowHandle) {
            let mut state = self.state.lock().expect("fake host lock");
            state.hides.push(handle);
            state.visible_and_focused = false;
        }

        fn is_visible_and_focused(&self, _handle: NativeWindowHandle) -> bool {
            self.state
                .lock()
                .expect("fake host lock")
                .visible_and_focused
        }
    }

    struct SummonHarness {
        window: AnyWindowHandle,
        panel: Entity<Panel>,
        host: Arc<FakeWindowHost>,
        controller: Rc<RefCell<SummonController>>,
    }

    fn build_test_panel(
        appearance: Appearance,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Panel> {
        cx.new(|cx| {
            let config = PanelConfig {
                appearance,
                status: PanelStatus::Ready,
                ..PanelConfig::default()
            };
            let mut view = Panel::new(config, window, cx);
            view.observe_blur_dismiss(window, cx);
            view
        })
    }

    fn attach_test_dismiss(
        panel: &Entity<Panel>,
        controller: Rc<RefCell<SummonController>>,
        cx: &mut App,
    ) {
        cx.subscribe(panel, move |_, event: &PanelEvent, cx| {
            if matches!(event, PanelEvent::Dismiss) {
                controller.borrow_mut().schedule_dismiss(cx);
            }
        })
        .detach();
    }

    fn open_summon_harness(
        cx: &mut TestAppContext,
        appearance: Appearance,
        monitor: MonitorWorkArea,
    ) -> SummonHarness {
        let host = FakeWindowHost::new(appearance.accessibility, monitor);
        let handle = NativeWindowHandle(42);
        let controller = Rc::new(RefCell::new(SummonController::new(
            handle,
            Arc::clone(&host) as Arc<dyn WindowHost>,
        )));
        let dismiss_ctrl = Rc::clone(&controller);

        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            panel::init(cx);
            prepare_theme(appearance, cx);
            let options = resident_window_options(appearance, host.starts_hidden(), cx);
            assert!(
                !options.show && !options.focus,
                "resident window must pre-create hidden without stealing focus"
            );
            let (window, panel) = gpui_kit::open_window(options, cx, |window, cx| {
                build_test_panel(appearance, window, cx)
            })
            .expect("open summon test window");
            attach_test_dismiss(&panel, dismiss_ctrl, cx);
            (window, panel)
        });

        let harness = SummonHarness {
            window,
            panel,
            host,
            controller,
        };
        harness.settle(cx);
        harness
    }

    impl SummonHarness {
        fn with<R>(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut Window, &mut App) -> R,
        ) -> R {
            cx.update_window(self.window, |_, window, cx| act(window, cx))
                .expect("update summon window")
        }

        fn settle(&self, cx: &mut TestAppContext) {
            for _ in 0..3 {
                cx.run_until_parked();
                self.with(cx, |window, cx| window.render_frame(cx));
            }
            cx.run_until_parked();
        }

        fn send(&self, command: HostCommand, cx: &mut TestAppContext) {
            let panel = self.panel.clone();
            let ctrl = Rc::clone(&self.controller);
            self.with(cx, |window, cx| {
                ctrl.borrow_mut()
                    .handle_command(command, window, &panel, cx);
            });
            self.settle(cx);
        }

        fn press(&self, key: &str, cx: &mut TestAppContext) {
            self.with(cx, |window, cx| window.press(key, cx));
            self.settle(cx);
        }

        fn type_text(&self, text: &str, cx: &mut TestAppContext) {
            self.with(cx, |window, cx| window.input(text, cx));
            self.settle(cx);
        }

        fn is_input_focused(&self, cx: &mut TestAppContext) -> bool {
            let panel = self.panel.clone();
            self.with(cx, |window, cx| {
                panel.update(cx, |panel, cx| panel.is_input_focused(window, cx))
            })
        }
    }

    fn standard_monitor() -> MonitorWorkArea {
        MonitorWorkArea {
            work_area: RectPx {
                x: 0,
                y: 0,
                width: 1920,
                height: 1040,
            },
            dpi: BASE_DPI,
        }
    }

    fn acrylic_supported_appearance() -> Appearance {
        Appearance {
            choice: ThemeChoice::Dark,
            backdrop: BackdropPreference::Acrylic,
            user_reduce_motion: false,
            accessibility: SystemAccessibility {
                backdrop_supported: true,
                ..SystemAccessibility::default()
            },
        }
    }

    #[gpui_kit::test]
    fn summon_fake_host_show_focus_and_escape_ladder(cx: &mut TestAppContext) {
        let app = open_summon_harness(cx, acrylic_supported_appearance(), standard_monitor());

        // Pre-created hidden: no shows or hides have occurred yet.
        assert!(!app.controller.borrow().is_visible());
        assert!(app.host.shows().is_empty());
        assert!(app.host.hides().is_empty());

        // First summon reveals, centers on the invoking monitor, and focuses search input.
        app.send(
            HostCommand::ToggleSummon {
                received_at: Instant::now(),
            },
            cx,
        );
        assert!(app.controller.borrow().is_visible());
        assert_eq!(app.controller.borrow().summon_count(), 1);
        assert_eq!(
            app.host.shows(),
            vec![(
                NativeWindowHandle(42),
                Some(RectPx {
                    x: 580,
                    y: 260,
                    width: 760,
                    height: 520,
                }),
            )]
        );
        assert!(
            app.is_input_focused(cx),
            "summon must focus input immediately"
        );

        // Esc clears typed query first without hiding; second Esc dismisses and hides.
        app.type_text("notes", cx);
        app.press("escape", cx);
        assert!(app.controller.borrow().is_visible());
        assert!(app.host.hides().is_empty());

        app.press("escape", cx);
        assert!(!app.controller.borrow().is_visible());
        assert_eq!(app.host.hides(), vec![NativeWindowHandle(42)]);
    }

    #[gpui_kit::test]
    fn summon_toggle_recenter_and_blur_dismiss(cx: &mut TestAppContext) {
        let app = open_summon_harness(cx, acrylic_supported_appearance(), standard_monitor());

        // Summon onto a secondary 150% DPI left monitor re-centers cleanly.
        app.host.set_monitor(MonitorWorkArea {
            work_area: RectPx {
                x: -2560,
                y: 0,
                width: 2560,
                height: 1400,
            },
            dpi: 144,
        });
        app.send(
            HostCommand::ToggleSummon {
                received_at: Instant::now(),
            },
            cx,
        );
        assert!(app.controller.borrow().is_visible());
        assert_eq!(
            app.controller.borrow().last_target_rect(),
            Some(RectPx {
                x: -1850,
                y: 310,
                width: 1140,
                height: 780,
            })
        );

        // Toggle hotkey while already visible and focused hides the window.
        app.send(
            HostCommand::ToggleSummon {
                received_at: Instant::now(),
            },
            cx,
        );
        assert!(!app.controller.borrow().is_visible());
        assert_eq!(app.host.hides().len(), 1);

        // Summon again, activate, then blur via `deactivate_window()` to prove end-to-end blur hide.
        app.send(
            HostCommand::Summon {
                received_at: Instant::now(),
            },
            cx,
        );
        app.with(cx, |window, _| window.activate_window());
        app.settle(cx);
        VisualTestContext::from_window(app.window, cx).deactivate_window();
        app.settle(cx);
        assert!(!app.controller.borrow().is_visible());
        assert_eq!(app.host.hides().len(), 2);

        // Dismiss while already hidden is idempotent (no duplicate hide calls).
        cx.update(|cx| app.controller.borrow_mut().schedule_dismiss(cx));
        app.settle(cx);
        assert_eq!(app.host.hides().len(), 2);
    }

    #[test]
    fn summon_high_contrast_and_reduced_transparency_force_opaque_matte() {
        for backdrop in [
            BackdropPreference::Acrylic,
            BackdropPreference::Mica,
            BackdropPreference::MicaAlt,
        ] {
            let hc = Appearance {
                choice: ThemeChoice::Dark,
                backdrop,
                user_reduce_motion: false,
                accessibility: SystemAccessibility {
                    high_contrast: true,
                    reduced_transparency: false,
                    reduced_motion: false,
                    backdrop_supported: true,
                },
            };
            assert_eq!(hc.effective_backdrop(), BackdropPreference::Opaque);
            assert!(!hc.glass_active());
            assert_eq!(
                hc.window_background(),
                WindowBackgroundAppearance::Transparent
            );

            let rt = Appearance {
                accessibility: SystemAccessibility {
                    high_contrast: false,
                    reduced_transparency: true,
                    reduced_motion: false,
                    backdrop_supported: true,
                },
                ..hc
            };
            assert_eq!(rt.effective_backdrop(), BackdropPreference::Opaque);
            assert!(!rt.glass_active());
            assert_eq!(
                rt.window_background(),
                WindowBackgroundAppearance::Transparent
            );

            let unsupported = Appearance {
                accessibility: SystemAccessibility {
                    high_contrast: false,
                    reduced_transparency: false,
                    reduced_motion: false,
                    backdrop_supported: false,
                },
                ..hc
            };
            assert_eq!(unsupported.effective_backdrop(), BackdropPreference::Opaque);
            assert!(!unsupported.glass_active());
            assert_eq!(
                unsupported.window_background(),
                WindowBackgroundAppearance::Opaque
            );
        }
    }

    #[gpui_kit::test]
    fn summon_live_accessibility_override_disables_glass_and_motion(cx: &mut TestAppContext) {
        let initial = acrylic_supported_appearance();
        let app = open_summon_harness(cx, initial, standard_monitor());
        assert!(cx.read(VaneTheme::get).glass);
        assert!(!cx.read(|cx| cx.reduce_motion()));
        assert_eq!(
            initial.window_background(),
            WindowBackgroundAppearance::Blurred
        );

        // Live High Contrast + Reduced Motion overrides user Acrylic and enabled motion.
        app.send(
            HostCommand::AccessibilityChanged(SystemAccessibility {
                high_contrast: true,
                reduced_transparency: false,
                reduced_motion: true,
                backdrop_supported: true,
            }),
            cx,
        );
        assert!(!cx.read(VaneTheme::get).glass);
        assert!(cx.read(|cx| cx.reduce_motion()));
        assert_eq!(
            motion::effective_duration(motion::SUMMON, cx.read(|cx| cx.reduce_motion())),
            Duration::ZERO
        );

        // Reduced Transparency alone forces opaque matte while allowing motion when OS allows it.
        app.send(
            HostCommand::AccessibilityChanged(SystemAccessibility {
                high_contrast: false,
                reduced_transparency: true,
                reduced_motion: false,
                backdrop_supported: true,
            }),
            cx,
        );
        assert!(!cx.read(VaneTheme::get).glass);
        assert!(!cx.read(|cx| cx.reduce_motion()));
    }

    #[gpui_kit::test]
    fn summon_hotkey_conflict_fallback_and_focus_denied_surface_localized_notices(
        cx: &mut TestAppContext,
    ) {
        let primary_ok = resolve_hotkey_registration(|choice| match choice {
            HotkeyChoice::Primary => HotkeyAttempt::Registered,
            HotkeyChoice::Fallback => HotkeyAttempt::Failed(0),
        });
        assert_eq!(
            primary_ok,
            HotkeyRegistration::Registered(HotkeyChoice::Primary)
        );
        assert_eq!(hotkey_notice(&primary_ok), None);

        // Conflict on Alt+Space falls back to Ctrl+Alt+Space and surfaces localized notice.
        let conflict_fallback = resolve_hotkey_registration(|choice| match choice {
            HotkeyChoice::Primary => HotkeyAttempt::AlreadyRegistered,
            HotkeyChoice::Fallback => HotkeyAttempt::Registered,
        });
        assert_eq!(
            conflict_fallback,
            HotkeyRegistration::ConflictFallback {
                preferred: PREFERRED_HOTKEY_LABEL,
                active: FALLBACK_HOTKEY_LABEL,
            }
        );

        let unavailable = resolve_hotkey_registration(|_| HotkeyAttempt::AlreadyRegistered);
        assert_eq!(unavailable, HotkeyRegistration::Unavailable);

        let monitor = MonitorWorkArea {
            work_area: RectPx {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            dpi: BASE_DPI,
        };
        let app = open_summon_harness(cx, Appearance::default(), monitor);

        app.send(HostCommand::HotkeyStatus(conflict_fallback), cx);
        let fallback_notice = app
            .panel
            .read_with(cx, |p, _| p.notice().map(str::to_owned));
        assert_eq!(
            fallback_notice.as_deref(),
            Some(l10n::format("hotkey-fallback", &[("shortcut", FALLBACK_HOTKEY_LABEL)]).as_str())
        );

        // Unavailable hotkey surfaces unavailable notice.
        app.send(HostCommand::HotkeyStatus(unavailable), cx);
        let unavail_notice = app
            .panel
            .read_with(cx, |p, _| p.notice().map(str::to_owned));
        assert_eq!(
            unavail_notice.as_deref(),
            Some(l10n::text("hotkey-unavailable").as_str())
        );

        // Denied foreground focus during summon surfaces focus-denied notice cleanly.
        app.host.set_focus_outcome(FocusOutcome::Denied);
        app.send(
            HostCommand::Summon {
                received_at: Instant::now(),
            },
            cx,
        );
        assert_eq!(
            app.controller.borrow().last_focus_outcome(),
            Some(FocusOutcome::Denied)
        );
        let denied_notice = app
            .panel
            .read_with(cx, |p, _| p.notice().map(str::to_owned));
        assert_eq!(
            denied_notice.as_deref(),
            Some(l10n::text("focus-denied").as_str())
        );
    }

    #[test]
    fn summon_monitor_centering_handles_dpi_scales_negative_coords_and_clamping() {
        // 100% DPI (96), taskbar inset on bottom (1040 px work height).
        let r100 = center_on_monitor(
            MonitorWorkArea {
                work_area: RectPx {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1040,
                },
                dpi: 96,
            },
            760.0,
            520.0,
        );
        assert_eq!(
            r100,
            RectPx {
                x: 580,
                y: 260,
                width: 760,
                height: 520,
            }
        );

        // 200% DPI (192) on a 4K monitor with left offset.
        let r200 = center_on_monitor(
            MonitorWorkArea {
                work_area: RectPx {
                    x: -3840,
                    y: 40,
                    width: 3840,
                    height: 2080,
                },
                dpi: 192,
            },
            760.0,
            520.0,
        );
        assert_eq!(
            r200,
            RectPx {
                x: -2680,
                y: 560,
                width: 1520,
                height: 1040,
            }
        );

        // Tiny monitor clamps dimensions to fit strictly inside the work area.
        let clamped = center_on_monitor(
            MonitorWorkArea {
                work_area: RectPx {
                    x: 100,
                    y: 50,
                    width: 640,
                    height: 480,
                },
                dpi: 144,
            },
            760.0,
            520.0,
        );
        assert_eq!(
            clamped,
            RectPx {
                x: 100,
                y: 50,
                width: 640,
                height: 480,
            }
        );
    }
}
