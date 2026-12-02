//! Headless GPUI contract tests for resident summon, monitor centering,
//! accessibility overrides, and global hotkey fallback notices.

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

    fn show_and_focus(&self, handle: NativeWindowHandle, target: Option<RectPx>) -> FocusOutcome {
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

fn build_test_panel(appearance: Appearance, window: &mut Window, cx: &mut App) -> Entity<Panel> {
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
    fn with<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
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

#[gpui_kit::test]
fn summon_invokes_on_summon_callback_once_per_show_and_never_on_hide(cx: &mut TestAppContext) {
    let app = open_summon_harness(cx, acrylic_supported_appearance(), standard_monitor());
    let summons = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&summons);
    app.controller
        .borrow_mut()
        .set_on_summon(Some(Arc::new(move || {
            *counter.lock().expect("summon counter") += 1;
        })));
    let count = || *summons.lock().expect("summon counter");

    app.send(
        HostCommand::ToggleSummon {
            received_at: Instant::now(),
        },
        cx,
    );
    assert_eq!(count(), 1, "toggle-show must notify the resident workers");

    app.send(HostCommand::Dismiss, cx);
    assert_eq!(count(), 1, "hiding must not trigger a summon refresh");

    app.send(
        HostCommand::Summon {
            received_at: Instant::now(),
        },
        cx,
    );
    assert_eq!(count(), 2, "wake-driven summon must notify as well");
}
