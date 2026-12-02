//! Headless GPUI contract tests for Vane's Settings Workbench (`cargo test -p vane-ui workbench_ui`).
//!
//! Verifies WCAG AA contrast (`>= 4.5:1` text, `>= 3.0:1` controls/borders) in Dark & Light
//! Deep Water + Vane amber palettes, live theme & OS accessibility overrides, failed hotkey
//! rebind visibility & retention, corrupt store recovery banner, provider/backdrop persistence,
//! narrow (`390 px`) and desktop rendering, and Fluent `.ftl` key parity.

use std::sync::{Arc, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, App, Bounds, ElementId, Entity, Pixels, Point, Rgba, TestAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};

use super::titlebar::{Control, DRAG_ID, TITLE_ID, TITLEBAR_ID};
use super::{
    CorruptStoreNotice, HOTKEY_PRESETS, HotkeyRebindFeedback, ProviderKind, Workbench,
    WorkbenchCommand, WorkbenchConfig, WorkbenchIndexStatus, WorkbenchProviderToggles,
    WorkbenchSection, WorkbenchSnapshot, WorkbenchUpdate,
};
use crate::l10n;
use crate::theme::contrast::{
    MIN_CONTROL_CONTRAST, MIN_TEXT_CONTRAST, composite, meets_control_aa, meets_text_aa, ratio,
};
use crate::theme::{
    Appearance, BackdropPreference, Mode, Palette, SystemAccessibility, ThemeChoice, VaneTheme,
    metrics, prepare_theme,
};

const WHITE: Rgba = Rgba {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};
const BLACK: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

struct WorkbenchHarness {
    window: AnyWindowHandle,
    workbench: Entity<Workbench>,
    commands: Arc<Mutex<Vec<WorkbenchCommand>>>,
}

fn open_workbench(
    cx: &mut TestAppContext,
    initial: WorkbenchSnapshot,
    width: Pixels,
    height: Pixels,
) -> WorkbenchHarness {
    let commands: Arc<Mutex<Vec<WorkbenchCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&commands);
    let appearance = initial.appearance;
    let config = WorkbenchConfig {
        initial,
        on_command: Some(Arc::new(move |cmd| {
            sink.lock().expect("commands lock").push(cmd);
        })),
    };

    let (window, workbench) = cx.update(|cx| {
        gpui_kit::init(cx);
        prepare_theme(appearance, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(width, height),
            })),
            ..WindowOptions::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workbench::new(config, window, cx))
        })
        .expect("open workbench test window")
    });

    let harness = WorkbenchHarness {
        window,
        workbench,
        commands,
    };
    harness.settle(cx);
    harness
}

impl WorkbenchHarness {
    fn with<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| act(window, cx))
            .expect("update workbench window")
    }

    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            self.with(cx, |window, cx| window.render_frame(cx));
        }
        cx.run_until_parked();
    }

    fn click(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) {
        let id = id.into();
        self.with(cx, |window, cx| window.click(id, cx));
        self.settle(cx);
    }

    fn has_element(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) -> bool {
        let id = id.into();
        self.with(cx, |window, _| window.try_find(id).is_some())
    }

    fn bounds(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) -> Option<Bounds<Pixels>> {
        let id = id.into();
        self.with(cx, |window, _| {
            window.try_find(id).map(|snap| snap.bounds())
        })
    }

    fn label(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) -> Option<String> {
        let id = id.into();
        self.with(cx, |window, _| {
            window
                .try_find(id)
                .and_then(|snap| snap.label().map(str::to_owned))
        })
    }

    fn commands(&self) -> Vec<WorkbenchCommand> {
        self.commands.lock().expect("commands lock").clone()
    }
}

fn assert_surface_aa(name: &str, surface: Rgba, p: &Palette, mode: Mode, glass: bool) {
    for (ink_name, ink) in [
        ("text", p.text),
        ("muted", p.muted),
        ("amber", p.amber),
        ("danger", p.danger),
    ] {
        let r = ratio(composite(ink, surface), surface);
        assert!(
            meets_text_aa(ink, surface),
            "{ink_name} on {name} ({mode:?} glass={glass}): {r:.2} < {MIN_TEXT_CONTRAST}"
        );
    }
    for (ctrl_name, ctrl) in [
        ("control_border", p.control_border),
        ("amber", p.amber),
        ("success", p.success),
        ("warning", p.warning),
        ("danger", p.danger),
    ] {
        let r = ratio(composite(ctrl, surface), surface);
        assert!(
            meets_control_aa(ctrl, surface),
            "{ctrl_name} on {name} ({mode:?} glass={glass}): {r:.2} < {MIN_CONTROL_CONTRAST}"
        );
    }
}

fn assert_palette_wcag_aa(mode: Mode, glass: bool) {
    let p = Palette::new(mode, glass);
    for backdrop in [WHITE, BLACK] {
        let panel = composite(p.panel, backdrop);
        let chrome = composite(p.chrome, panel);
        let pane = composite(p.pane, panel);
        let well = composite(p.well, pane);
        let raised = composite(p.raised, panel);
        let danger_banner = composite(p.danger_wash, raised);

        for (name, surface) in [
            ("panel", panel),
            ("chrome", chrome),
            ("pane", pane),
            ("well", well),
            ("raised", raised),
        ] {
            assert_surface_aa(name, surface, &p, mode, glass);
        }

        let danger_on_wash = ratio(composite(p.danger, danger_banner), danger_banner);
        assert!(
            meets_text_aa(p.danger, danger_banner),
            "danger on danger_wash ({mode:?} glass={glass}): {danger_on_wash:.2} < {MIN_TEXT_CONTRAST}"
        );
    }

    let amber_bg = composite(p.amber, composite(p.panel, WHITE));
    let on_amber_ratio = ratio(composite(p.on_amber, amber_bg), amber_bg);
    assert!(
        meets_text_aa(p.on_amber, amber_bg),
        "on_amber ({mode:?} glass={glass}): {on_amber_ratio:.2} < {MIN_TEXT_CONTRAST}"
    );
}

#[test]
fn palette_wcag_aa_text_and_controls_meet_thresholds_in_dark_and_light() {
    for mode in [Mode::Light, Mode::Dark] {
        for glass in [false, true] {
            assert_palette_wcag_aa(mode, glass);
        }
    }
}

#[gpui_kit::test]
async fn live_theme_switch_and_accessibility_overrides_update_workbench(cx: &mut TestAppContext) {
    let initial = WorkbenchSnapshot {
        appearance: Appearance {
            choice: ThemeChoice::Light,
            backdrop: BackdropPreference::Acrylic,
            user_reduce_motion: false,
            accessibility: SystemAccessibility {
                high_contrast: false,
                reduced_transparency: false,
                reduced_motion: false,
                backdrop_supported: true,
            },
        },
        ..WorkbenchSnapshot::default()
    };
    let h = open_workbench(cx, initial, px(780.0), px(600.0));

    assert!(
        h.has_element("workbench-theme-dark", cx),
        "expected Theme Dark button in Workbench"
    );
    assert!(
        h.has_element("workbench-theme-light", cx) && h.has_element("workbench-theme-system", cx),
        "expected Theme System/Light/Dark controls"
    );

    // Click Dark theme -> emits SetTheme(Dark) and switches VaneTheme live.
    h.click("workbench-theme-dark", cx);
    assert!(
        h.commands()
            .contains(&WorkbenchCommand::SetTheme(ThemeChoice::Dark)),
        "clicking Dark must emit SetTheme(Dark)"
    );
    let theme = cx.update(|cx| VaneTheme::get(cx));
    assert_eq!(theme.mode, Mode::Dark, "live theme must switch to Dark");
    assert!(theme.glass, "Acrylic should be active before OS override");

    // Push OS High Contrast + reduced transparency override -> forces opaque matte + visible note.
    h.with(cx, |window, cx| {
        h.workbench.update(cx, |wb, cx| {
            wb.apply_update(
                WorkbenchUpdate::Accessibility(SystemAccessibility {
                    high_contrast: true,
                    reduced_transparency: true,
                    reduced_motion: true,
                    backdrop_supported: true,
                }),
                window,
                cx,
            );
        });
    });
    h.settle(cx);

    let after = cx.update(|cx| VaneTheme::get(cx));
    assert!(
        !after.glass,
        "OS High Contrast / reduced transparency must override Acrylic to opaque matte"
    );
    assert!(
        h.has_element("workbench-backdrop-override-note", cx),
        "OS matte override must show visible inline note"
    );
}

#[gpui_kit::test]
async fn failed_hotkey_rebind_shows_visible_status_and_retains_working_binding(
    cx: &mut TestAppContext,
) {
    let initial = WorkbenchSnapshot {
        active_hotkey: Some("Alt+Space".to_owned()),
        ..WorkbenchSnapshot::default()
    };
    let h = open_workbench(cx, initial, px(780.0), px(600.0));

    // Navigate to Hotkey rail section -> brings preset buttons cleanly into viewport.
    h.click("workbench-rail-hotkey", cx);
    assert!(HOTKEY_PRESETS.contains(&"Ctrl+Alt+Space"));
    h.click("workbench-hotkey-preset-1", cx);
    assert!(
        h.commands()
            .contains(&WorkbenchCommand::RebindHotkey("Ctrl+Alt+Space".to_owned())),
        "clicking Ctrl+Alt+Space preset must emit RebindHotkey"
    );

    // Simulate failed rebind from transactional rebinder -> must show visible error and retain Alt+Space.
    h.with(cx, |window, cx| {
        h.workbench.update(cx, |wb, cx| {
            wb.apply_update(
                WorkbenchUpdate::HotkeyResult {
                    active: Some("Alt+Space".to_owned()),
                    feedback: HotkeyRebindFeedback::Failed {
                        attempted: "Ctrl+Alt+Space".to_owned(),
                        kept: Some("Alt+Space".to_owned()),
                        detail: "already in use by another app".to_owned(),
                    },
                },
                window,
                cx,
            );
        });
    });
    h.settle(cx);

    let state = h.with(cx, |_, cx| h.workbench.read(cx).state().clone());
    assert_eq!(
        state.active_hotkey.as_deref(),
        Some("Alt+Space"),
        "failed rebind must keep previous working hotkey"
    );
    let feedback_label = h
        .label("workbench-hotkey-feedback", cx)
        .expect("failed rebind must render visible inline feedback element");
    assert!(
        feedback_label.contains("Ctrl+Alt+Space") && feedback_label.contains("Alt+Space"),
        "inline feedback must mention attempted failure and retained shortcut, got: {feedback_label}"
    );

    // Unregistered / unavailable hotkey renders localized Unavailable badge and kept: None feedback.
    h.with(cx, |window, cx| {
        h.workbench.update(cx, |wb, cx| {
            wb.apply_update(
                WorkbenchUpdate::HotkeyResult {
                    active: None,
                    feedback: HotkeyRebindFeedback::Failed {
                        attempted: "Alt+Space".to_owned(),
                        kept: None,
                        detail: l10n::text("hotkey-err-already-registered"),
                    },
                },
                window,
                cx,
            );
        });
    });
    h.settle(cx);
    assert_eq!(
        h.label("workbench-active-hotkey", cx).as_deref(),
        Some(l10n::text("workbench-hotkey-unavailable").as_str())
    );
}

#[gpui_kit::test]
async fn corrupt_store_banner_surfaces_status_and_triggers_recovery(cx: &mut TestAppContext) {
    let initial = WorkbenchSnapshot {
        corrupt_store: Some(CorruptStoreNotice {
            backup_name: "launch.toml.corrupt-1700000000".to_owned(),
            reason: "invalid TOML syntax".to_owned(),
        }),
        ..WorkbenchSnapshot::default()
    };
    let h = open_workbench(cx, initial, px(780.0), px(600.0));

    assert!(
        h.has_element("workbench-corrupt-banner", cx),
        "corrupt settings store must surface visible recovery banner"
    );
    assert!(
        h.has_element("workbench-recover-defaults", cx),
        "corrupt settings banner must expose explicit recovery action button"
    );

    h.click("workbench-recover-defaults", cx);
    assert!(
        h.commands()
            .contains(&WorkbenchCommand::RecoverCorruptStore),
        "clicking recovery button must emit RecoverCorruptStore"
    );

    // Once app confirms save succeeded, banner clears cleanly.
    h.with(cx, |window, cx| {
        h.workbench.update(cx, |wb, cx| {
            wb.apply_update(WorkbenchUpdate::CorruptStoreCleared, window, cx);
        });
    });
    h.settle(cx);
    assert!(
        !h.has_element("workbench-corrupt-banner", cx),
        "corrupt banner must disappear once CorruptStoreCleared is applied"
    );
}

fn verify_workbench_at_width(cx: &mut TestAppContext, width: Pixels, label: &str) {
    let initial = WorkbenchSnapshot {
        appearance: Appearance {
            choice: ThemeChoice::Dark,
            backdrop: BackdropPreference::Mica,
            user_reduce_motion: true,
            accessibility: SystemAccessibility {
                backdrop_supported: true,
                ..SystemAccessibility::default()
            },
        },
        providers: WorkbenchProviderToggles::default(),
        index_status: WorkbenchIndexStatus::AccountUnavailable { roots: 2 },
        ..WorkbenchSnapshot::default()
    };
    let h = open_workbench(cx, initial, width, px(720.0));

    for section in WorkbenchSection::ALL {
        let bounds = h.bounds(section.id(), cx);
        assert!(
            bounds.is_some_and(|b| b.size.width > px(0.0) && b.right() <= width + px(1.0)),
            "{label}: expected implemented rail section {} within viewport, got {bounds:?}",
            section.id()
        );
    }
    for forbidden in [
        "workbench-rail-clipboard",
        "workbench-rail-snippets",
        "workbench-rail-aliases",
        "workbench-roots-add",
    ] {
        assert!(
            !h.has_element(forbidden, cx),
            "{label}: unimplemented control {forbidden} must stay hidden"
        );
    }

    h.click("workbench-rail-providers", cx);
    h.click(ProviderKind::Calculator.id(), cx);
    h.click("workbench-rail-appearance", cx);
    h.click("workbench-backdrop-opaque", cx);
    let cmds = h.commands();
    assert!(
        cmds.contains(&WorkbenchCommand::ToggleProvider {
            provider: ProviderKind::Calculator,
            enabled: false,
        }),
        "{label}: toggling calculator must emit ToggleProvider(Calculator, false)"
    );
    assert!(
        cmds.contains(&WorkbenchCommand::SetBackdrop(BackdropPreference::Opaque)),
        "{label}: clicking Matte must emit SetBackdrop(Opaque)"
    );

    h.click("workbench-rail-index", cx);
    let index_label = h
        .label("workbench-index-status-badge", cx)
        .expect("index status badge must render");
    let expected_denied = l10n::text("workbench-index-account-unavailable");
    assert!(
        index_label.contains(&expected_denied),
        "{label}: expected ACCESS_DENIED copy `{expected_denied}`, got `{index_label}`"
    );

    h.with(cx, |window, cx| {
        h.workbench.update(cx, |wb, cx| {
            wb.apply_update(
                WorkbenchUpdate::IndexStatus(WorkbenchIndexStatus::BusyTemporary),
                window,
                cx,
            );
        });
    });
    h.settle(cx);
    let busy_label = h
        .label("workbench-index-status-badge", cx)
        .expect("busy status badge must render");
    let expected_busy = l10n::text("workbench-index-busy");
    assert!(
        busy_label.contains(&expected_busy),
        "{label}: expected PIPE_BUSY copy `{expected_busy}`, got `{busy_label}`"
    );
}

#[gpui_kit::test]
async fn provider_toggles_backdrop_index_states_narrow_and_desktop_render_cleanly(
    cx: &mut TestAppContext,
) {
    for (width, label) in [(px(390.0), "narrow-390"), (px(820.0), "desktop-820")] {
        verify_workbench_at_width(cx, width, label);
    }
}

#[gpui_kit::test]
async fn panel_settings_button_and_ctrl_comma_open_workbench(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::panel::{self, Panel, PanelConfig, PanelEvent, PanelStatus};

    let open_count = Arc::new(AtomicUsize::new(0));
    let sink = Arc::clone(&open_count);
    let events: Arc<Mutex<Vec<PanelEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);

    let (window, _panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        panel::init(cx);
        let appearance = Appearance {
            choice: ThemeChoice::Dark,
            backdrop: BackdropPreference::Opaque,
            user_reduce_motion: true,
            accessibility: SystemAccessibility::default(),
        };
        prepare_theme(appearance, cx);
        let config = PanelConfig {
            appearance,
            status: PanelStatus::Ready,
            on_open_settings: Some(Arc::new(move || {
                sink.fetch_add(1, Ordering::Relaxed);
            })),
            ..PanelConfig::default()
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(390.0), px(520.0)),
            })),
            ..WindowOptions::default()
        };
        let (window, panel) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Panel::new(config, window, cx))
        })
        .expect("open panel window");
        cx.subscribe(&panel, move |_, event: &PanelEvent, _| {
            seen.lock().expect("events lock").push(event.clone());
        })
        .detach();
        (window, panel)
    });

    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .expect("render panel");
    }

    // Click gear button in narrow panel header.
    cx.update_window(window, |_, w, cx| w.click("open-settings", cx))
        .expect("click open-settings");
    cx.run_until_parked();
    assert_eq!(open_count.load(Ordering::Relaxed), 1);

    // Press Ctrl+, shortcut.
    cx.update_window(window, |_, w, cx| w.press("ctrl-,", cx))
        .expect("press ctrl-,");
    cx.run_until_parked();
    assert_eq!(open_count.load(Ordering::Relaxed), 2);
    let open_events = events
        .lock()
        .expect("events lock")
        .iter()
        .filter(|e| matches!(e, PanelEvent::OpenSettings))
        .count();
    assert_eq!(open_events, 2, "expected 2 PanelEvent::OpenSettings events");
}

#[test]
fn workbench_ftl_keys_exist_and_are_non_empty() {
    let b = l10n::bundle();
    for key in [
        "panel-open-settings",
        "workbench-title",
        "workbench-titlebar-minimize",
        "workbench-titlebar-maximize",
        "workbench-titlebar-restore",
        "workbench-titlebar-close",
        "workbench-rail-all",
        "workbench-rail-appearance",
        "workbench-rail-hotkey",
        "workbench-rail-providers",
        "workbench-rail-index",
        "workbench-card-theme-title",
        "workbench-card-theme-desc",
        "workbench-theme-system",
        "workbench-theme-light",
        "workbench-theme-dark",
        "workbench-reduce-motion-label",
        "workbench-reduce-motion-os-note",
        "workbench-card-backdrop-title",
        "workbench-card-backdrop-desc",
        "workbench-backdrop-acrylic",
        "workbench-backdrop-mica",
        "workbench-backdrop-mica-alt",
        "workbench-backdrop-opaque",
        "workbench-backdrop-forced-high-contrast",
        "workbench-backdrop-forced-transparency",
        "workbench-backdrop-forced-unsupported",
        "workbench-card-hotkey-title",
        "workbench-card-hotkey-desc",
        "workbench-hotkey-current",
        "workbench-hotkey-unavailable",
        "workbench-hotkey-placeholder",
        "workbench-hotkey-apply",
        "workbench-hotkey-saved",
        "workbench-hotkey-failed",
        "workbench-hotkey-failed-none",
        "workbench-card-providers-title",
        "workbench-card-providers-desc",
        "workbench-provider-index",
        "workbench-provider-files",
        "workbench-provider-apps",
        "workbench-provider-windows",
        "workbench-provider-calculator",
        "workbench-provider-content",
        "workbench-card-index-title",
        "workbench-card-index-desc",
        "workbench-index-checking",
        "workbench-index-online",
        "workbench-index-building",
        "workbench-index-unknown-revision",
        "workbench-index-busy",
        "workbench-index-degraded",
        "workbench-index-offline",
        "workbench-index-account-unavailable",
        "workbench-index-refresh",
        "workbench-corrupt-title",
        "workbench-corrupt-detail",
        "workbench-corrupt-recover",
    ] {
        let value = b.get(key).unwrap_or_default();
        assert!(
            !value.is_empty(),
            "missing or empty Workbench .ftl key: {key}"
        );
    }
}

#[gpui_kit::test]
async fn workbench_window_slot_starts_checking_and_probes_index_on_first_open(
    cx: &mut TestAppContext,
) {
    use super::WorkbenchWindowSlot;

    let commands: Arc<Mutex<Vec<WorkbenchCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&commands);
    let initial = WorkbenchSnapshot::default();
    assert_eq!(initial.index_status, WorkbenchIndexStatus::Checking);

    cx.update(|cx| {
        gpui_kit::init(cx);
        prepare_theme(initial.appearance, cx);
        let mut slot = WorkbenchWindowSlot::new(
            initial,
            Some(Arc::new(move |cmd| {
                sink.lock().expect("commands lock").push(cmd);
            })),
        );
        slot.open_or_focus(cx);
    });
    cx.run_until_parked();

    let fired = commands.lock().expect("commands lock").clone();
    assert!(
        fired.contains(&WorkbenchCommand::RefreshIndexStatus),
        "opening Workbench must trigger RefreshIndexStatus probe rather than claiming offline"
    );
}

#[gpui_kit::test]
async fn workbench_window_hides_native_caption_and_keeps_the_taskbar_title(
    cx: &mut TestAppContext,
) {
    let options = cx.update(|cx| {
        gpui_kit::init(cx);
        super::workbench_window_options(cx)
    });
    let titlebar = options.titlebar.expect("workbench keeps a titlebar record");
    assert!(
        titlebar.appears_transparent,
        "the native caption must be hidden so the themed titlebar replaces it"
    );
    assert_eq!(
        titlebar.title.as_ref().map(|title| title.to_string()),
        Some(l10n::text("workbench-title")),
        "taskbar, Alt+Tab and screen readers still need the window title"
    );
    assert_eq!(
        options.window_decorations,
        Some(gpui_kit::WindowDecorations::Client),
        "client decorations are required for the drawn titlebar on every platform"
    );
}

#[test]
fn titlebar_controls_map_to_native_areas_and_distinct_localized_labels() {
    use gpui_kit::WindowControlArea;

    assert_eq!(Control::for_maximized(false), Control::Maximize);
    assert_eq!(Control::for_maximized(true), Control::Restore);
    assert_eq!(Control::Minimize.area(), WindowControlArea::Min);
    assert_eq!(Control::Maximize.area(), WindowControlArea::Max);
    assert_eq!(
        Control::Restore.area(),
        WindowControlArea::Max,
        "Restore must reuse the native maximize hit region"
    );
    assert_eq!(Control::Close.area(), WindowControlArea::Close);

    let all = [
        Control::Minimize,
        Control::Maximize,
        Control::Restore,
        Control::Close,
    ];
    let labels: Vec<String> = all
        .iter()
        .map(|control| l10n::text(control.label_key()))
        .collect();
    for (control, label) in all.iter().zip(&labels) {
        assert!(!label.is_empty(), "{control:?} needs a localized label");
        assert_ne!(
            label,
            control.label_key(),
            "{control:?} label key is missing"
        );
    }
    let mut unique = labels.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        labels.len(),
        "labels must be distinct: {labels:?}"
    );
}

#[gpui_kit::test]
async fn titlebar_fits_without_clipping_at_narrow_standard_and_maximized_widths(
    cx: &mut TestAppContext,
) {
    for (width, height) in [
        (px(390.0), px(720.0)),
        (px(420.0), px(720.0)),
        (px(780.0), px(600.0)),
        (px(1920.0), px(1080.0)),
    ] {
        let h = open_workbench(cx, WorkbenchSnapshot::default(), width, height);
        let bar = h
            .bounds(TITLEBAR_ID, cx)
            .expect("titlebar renders at every width");
        assert_eq!(bar.size.width, width, "{width:?}: bar spans the window");
        assert_eq!(
            bar.size.height,
            metrics::TITLEBAR_HEIGHT,
            "{width:?}: bar height"
        );
        assert!(
            bar.origin.y <= px(0.5),
            "{width:?}: bar sits at the very top"
        );

        let drag = h.bounds(DRAG_ID, cx).expect("drag region renders");
        let title = h.bounds(TITLE_ID, cx).expect("title renders");
        assert!(
            drag.size.width > px(0.0),
            "{width:?}: drag region must keep space"
        );
        assert!(
            title.size.width > px(24.0),
            "{width:?}: title is not squeezed out"
        );
        assert!(
            title.right() <= drag.right() + px(0.5),
            "{width:?}: title stays in drag region"
        );

        let controls = [Control::Minimize, Control::Maximize, Control::Close]
            .map(|control| (control, h.bounds(control.id(), cx)));
        let mut previous_right = drag.right();
        for (control, bounds) in controls {
            let bounds = bounds.unwrap_or_else(|| panic!("{width:?}: {control:?} is missing"));
            assert_eq!(bounds.size.width, metrics::TITLEBAR_CONTROL_WIDTH);
            assert!(
                bounds.size.height <= metrics::TITLEBAR_HEIGHT
                    && bounds.size.height >= metrics::TITLEBAR_HEIGHT - px(1.5),
                "{width:?}: {control:?} fills the bar below its 1 px bottom border"
            );
            assert!(
                bounds.origin.x >= previous_right - px(0.5),
                "{width:?}: {control:?} overlaps its neighbour"
            );
            assert!(
                bounds.right() <= width + px(0.5),
                "{width:?}: {control:?} is clipped"
            );
            previous_right = bounds.right();
        }
        assert!(
            (previous_right - width).abs() <= px(0.5),
            "{width:?}: Close must sit flush against the right edge"
        );
    }
}

#[gpui_kit::test]
async fn titlebar_controls_are_named_buttons_with_localized_labels(cx: &mut TestAppContext) {
    let h = open_workbench(cx, WorkbenchSnapshot::default(), px(420.0), px(720.0));
    for control in [Control::Minimize, Control::Maximize, Control::Close] {
        assert_eq!(
            h.label(control.id(), cx),
            Some(l10n::text(control.label_key())),
            "{control:?} must expose its localized accessible name"
        );
    }
}

/// Assert idle, hover and pressed ink of every control meets AA over the composited `bar`.
fn assert_titlebar_states_aa(p: &Palette, bar: Rgba, mode: Mode, glass: bool) {
    for control in [
        Control::Minimize,
        Control::Maximize,
        Control::Restore,
        Control::Close,
    ] {
        let hover = control.hover_colors(p);
        let pressed = control.pressed_colors(p);
        for (state, ink, surface) in [
            ("idle", p.text, bar),
            ("hover", hover.ink, composite(hover.fill, bar)),
            ("pressed", pressed.ink, composite(pressed.fill, bar)),
        ] {
            let r = ratio(composite(ink, surface), surface);
            assert!(
                meets_text_aa(ink, surface),
                "{control:?} {state} ({mode:?} glass={glass}): {r:.2} < {MIN_TEXT_CONTRAST}"
            );
        }
    }
    assert!(
        meets_text_aa(p.on_amber, composite(p.amber, bar)),
        "brand chevron ({mode:?} glass={glass}) must stay legible on the amber tile"
    );
}

#[test]
fn titlebar_control_states_meet_wcag_aa_in_dark_and_light() {
    for mode in [Mode::Light, Mode::Dark] {
        for glass in [false, true] {
            let p = Palette::new(mode, glass);
            for backdrop in [WHITE, BLACK] {
                let bar = composite(p.chrome, composite(p.panel, backdrop));
                assert_titlebar_states_aa(&p, bar, mode, glass);
            }
        }
    }
}

#[cfg(not(windows))]
#[gpui_kit::test]
async fn titlebar_close_button_closes_the_window_without_native_hit_testing(
    cx: &mut TestAppContext,
) {
    let h = open_workbench(cx, WorkbenchSnapshot::default(), px(420.0), px(720.0));
    h.with(cx, |window, cx| window.click(Control::Close.id(), cx));
    cx.run_until_parked();
    assert!(
        cx.update_window(h.window, |_, _, _| ()).is_err(),
        "Close must remove the window when the platform does not hit-test the caption"
    );
}
