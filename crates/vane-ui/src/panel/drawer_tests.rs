//! Headless GPUI contract tests for Vane's action drawer, shared dispatch, Esc ladder,
//! and stale target ID protection (`cargo test --workspace --locked actions_drawer`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, App, Bounds, ElementId, Entity, Pixels, Point, TestAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};
use vane_core::actions::{ActionId, ActionRequest, ActionTarget};
use vane_core::instant::evaluate_live;
use vane_core::query::{Revision, Scope, TargetId, WindowId, WindowTarget};
use vane_core::rank::{Candidate, Kind, Launch, SOURCE_CAP, Section, Target, rank_candidates};

use super::{Panel, PanelConfig, PanelEvent, PanelStatus, RowClickTarget, init};
use crate::l10n;
use crate::theme::{
    Appearance, BackdropPreference, SystemAccessibility, ThemeChoice, metrics, prepare_theme,
};

struct DrawerHarness {
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    events: Rc<RefCell<Vec<PanelEvent>>>,
    actions: Arc<Mutex<Vec<ActionRequest>>>,
    accept_actions: Arc<AtomicBool>,
}

fn open_drawer_panel(
    cx: &mut TestAppContext,
    choice: ThemeChoice,
    width: Pixels,
    height: Pixels,
) -> DrawerHarness {
    let appearance = Appearance {
        choice,
        backdrop: BackdropPreference::Opaque,
        user_reduce_motion: true,
        accessibility: SystemAccessibility::default(),
    };
    let actions: Arc<Mutex<Vec<ActionRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let accept_actions = Arc::new(AtomicBool::new(true));
    let events: Rc<RefCell<Vec<PanelEvent>>> = Rc::default();

    let action_sink = Arc::clone(&actions);
    let accept_flag = Arc::clone(&accept_actions);
    let config = PanelConfig {
        appearance,
        status: PanelStatus::Ready,
        on_action: Some(Arc::new(move |request| {
            if !accept_flag.load(Ordering::Acquire) {
                return false;
            }
            action_sink
                .lock()
                .expect("action sink lock")
                .push(request.clone());
            true
        })),
        ..PanelConfig::default()
    };

    let seen_events = Rc::clone(&events);
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        init(cx);
        prepare_theme(appearance, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(width, height),
            })),
            ..WindowOptions::default()
        };
        let (window, panel) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Panel::new(config, window, cx))
        })
        .expect("open drawer test window");
        cx.subscribe(&panel, move |_, event: &PanelEvent, _| {
            seen_events.borrow_mut().push(event.clone());
        })
        .detach();
        (window, panel)
    });

    let harness = DrawerHarness {
        window,
        panel,
        events,
        actions,
        accept_actions,
    };
    harness.settle(cx);
    harness
}

impl DrawerHarness {
    fn with<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| act(window, cx))
            .expect("update drawer window")
    }

    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            self.with(cx, |window, cx| window.render_frame(cx));
        }
        cx.run_until_parked();
    }

    fn type_text(&self, text: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| window.input(text, cx));
        self.settle(cx);
    }

    fn press(&self, key: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| window.press(key, cx));
        self.settle(cx);
    }

    fn click(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) {
        let id = id.into();
        self.with(cx, |window, cx| window.click(id, cx));
        self.settle(cx);
    }

    fn update<R>(
        &self,
        cx: &mut TestAppContext,
        act: impl FnOnce(&mut Panel, &mut Window, &mut gpui_kit::Context<Panel>) -> R,
    ) -> R {
        let panel = self.panel.clone();
        let out = self.with(cx, |window, cx| {
            panel.update(cx, |panel, cx| act(panel, window, cx))
        });
        self.settle(cx);
        out
    }

    fn read<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&Panel, &App) -> R) -> R {
        let panel = self.panel.clone();
        cx.read(|cx| act(panel.read(cx), cx))
    }

    fn is_input_focused(&self, cx: &mut TestAppContext) -> bool {
        let panel = self.panel.clone();
        self.with(cx, |window, cx| {
            panel.update(cx, |panel, cx| panel.is_input_focused(window, cx))
        })
    }

    fn query(&self, cx: &mut TestAppContext) -> String {
        let panel = self.panel.clone();
        self.with(cx, |_, cx| {
            panel.update(cx, |panel, cx| panel.query_text(cx))
        })
    }

    fn revision(&self, cx: &mut TestAppContext) -> Revision {
        self.read(cx, |panel, _| panel.revision())
    }

    fn bounds(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) -> Option<Bounds<Pixels>> {
        let id = id.into();
        self.with(cx, |window, _| {
            window.try_find(id).map(|snap| snap.bounds())
        })
    }

    fn dispatched(&self) -> Vec<ActionRequest> {
        self.actions.lock().expect("actions lock").clone()
    }

    fn clear_dispatched(&self) {
        self.actions.lock().expect("actions lock").clear();
        self.events.borrow_mut().clear();
    }

    fn has_dismiss_event(&self) -> bool {
        self.events
            .borrow()
            .iter()
            .any(|event| matches!(event, PanelEvent::Dismiss))
    }
}

fn sample_candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            id: TargetId::for_path(PathBuf::from("docs/report.md").as_path()),
            section: Section::Files,
            kind: Kind::File,
            title: "report.md".into(),
            detail: "docs".into(),
            keywords: String::new(),
            badge: "MD".into(),
            target: Target::Path(PathBuf::from("docs/report.md")),
        },
        Candidate {
            id: TargetId::for_path(PathBuf::from("docs/archive").as_path()),
            section: Section::Folders,
            kind: Kind::Folder,
            title: "archive".into(),
            detail: "docs".into(),
            keywords: String::new(),
            badge: "Folder".into(),
            target: Target::Path(PathBuf::from("docs/archive")),
        },
        Candidate {
            id: TargetId::for_app("editor"),
            section: Section::Apps,
            kind: Kind::App,
            title: "Report Editor".into(),
            detail: "C:/Apps/Editor.lnk".into(),
            keywords: "report".into(),
            badge: "App".into(),
            target: Target::App(Launch::Shortcut(PathBuf::from("C:/Apps/Editor.lnk"))),
        },
        Candidate {
            id: TargetId::for_window(WindowId(901)),
            section: Section::Windows,
            kind: Kind::Window,
            title: "Report Draft - Notes".into(),
            detail: "notes".into(),
            keywords: "report".into(),
            badge: "Window".into(),
            target: Target::Window(WindowTarget::from_hwnd(WindowId(901))),
        },
    ]
}

fn feed_candidates(
    app: &DrawerHarness,
    term: &str,
    candidates: &[Candidate],
    cx: &mut TestAppContext,
) {
    let rev = app.revision(cx);
    let found = rank_candidates(term, candidates, &[], SOURCE_CAP);
    let applied = app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx));
    assert!(applied, "expected current revision results to apply");
}

#[gpui_kit::test]
fn tab_and_ctrl_k_open_drawer_navigate_and_dispatch_exact_action(cx: &mut TestAppContext) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);
    feed_candidates(&app, "report", &sample_candidates(), cx);

    let selected_id = app
        .read(cx, |panel, _| panel.selected_target().cloned())
        .expect("selected file row");
    assert_eq!(selected_id.as_str(), "path:docs/report.md");

    // Tab opens drawer on action 0 without moving focus off search input.
    app.press("tab", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    assert_eq!(
        app.read(cx, |panel, _| panel.drawer_selected_index()),
        Some(0)
    );
    assert!(app.is_input_focused(cx));
    assert!(app.bounds("action-drawer", cx).is_some());

    // Arrows move drawer selection without changing the underlying result row.
    app.press("down", cx);
    app.press("down", cx);
    assert_eq!(
        app.read(cx, |panel, _| panel.drawer_selected_index()),
        Some(2)
    );
    assert_eq!(app.read(cx, |panel, _| panel.selected_slot()), 0);
    assert!(app.is_input_focused(cx));

    // Enter dispatches exact action (CopyPath at index 2), closes drawer, keeps input focus.
    app.press("enter", cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));

    let calls = app.dispatched();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].action, ActionId::CopyPath);
    assert_eq!(calls[0].target.target_id(), Some(&selected_id));

    // Ctrl+K toggles drawer open and closed cleanly.
    app.press("ctrl-k", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    app.press("ctrl-k", cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));
}

#[gpui_kit::test]
fn mouse_toggle_row_click_and_backdrop_close_restore_search_focus(cx: &mut TestAppContext) {
    let app = open_drawer_panel(cx, ThemeChoice::Light, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);
    feed_candidates(&app, "report", &sample_candidates(), cx);

    // Click footer actions button to open drawer.
    app.click("actions-toggle", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));

    // Click backdrop to dismiss drawer and keep focus in search input.
    app.click("drawer-backdrop", cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));

    // Re-open via button and click action index 3 (CopyFile).
    app.click("actions-toggle", cx);
    app.click(("drawer-action", 3usize), cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));

    let calls = app.dispatched();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].action, ActionId::CopyFile);
}

#[gpui_kit::test]
fn escape_ladder_closes_drawer_then_clears_query_and_scope_then_hides(cx: &mut TestAppContext) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.press("alt-2", cx);
    assert_eq!(app.read(cx, |panel, _| panel.scope()), Scope::Files);

    app.type_text("report", cx);
    feed_candidates(&app, "report", &sample_candidates(), cx);
    app.press("tab", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    app.clear_dispatched();

    // 1st Esc: closes drawer, restores focus to search input, keeps query & scope intact.
    app.press("escape", cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    assert!(app.is_input_focused(cx));
    assert_eq!(app.query(cx), "report");
    assert_eq!(app.read(cx, |panel, _| panel.scope()), Scope::Files);
    assert!(!app.has_dismiss_event());

    // 2nd Esc: clears query and resets scope to All, keeps focus, does not hide.
    app.press("escape", cx);
    assert_eq!(app.query(cx), "");
    assert_eq!(app.read(cx, |panel, _| panel.scope()), Scope::All);
    assert!(app.is_input_focused(cx));
    assert!(!app.has_dismiss_event());

    // 3rd Esc: emits Dismiss to hide the resident window.
    app.press("escape", cx);
    assert!(app.has_dismiss_event());
}

#[gpui_kit::test]
fn stale_target_id_and_revision_dismiss_drawer_and_never_dispatch_wrong_row(
    cx: &mut TestAppContext,
) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);

    let first_id = TargetId::for_path(PathBuf::from("docs/report-a.md").as_path());
    let first_batch = vec![Candidate {
        id: first_id.clone(),
        section: Section::Files,
        kind: Kind::File,
        title: "report-a.md".into(),
        detail: "docs".into(),
        keywords: String::new(),
        badge: "MD".into(),
        target: Target::Path(PathBuf::from("docs/report-a.md")),
    }];
    feed_candidates(&app, "report", &first_batch, cx);

    let first_rev = app.revision(cx);
    app.press("tab", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    assert_eq!(
        app.read(cx, |panel, _| panel.drawer_target_id().cloned()),
        Some(first_id.clone())
    );

    // Same-revision results replace slot 0 with a completely different file target.
    let replaced_id = TargetId::for_path(PathBuf::from("docs/report-b.md").as_path());
    let replaced_batch = vec![Candidate {
        id: replaced_id.clone(),
        section: Section::Files,
        kind: Kind::File,
        title: "report-b.md".into(),
        detail: "docs".into(),
        keywords: String::new(),
        badge: "MD".into(),
        target: Target::Path(PathBuf::from("docs/report-b.md")),
    }];
    feed_candidates(&app, "report", &replaced_batch, cx);

    // Drawer MUST auto-dismiss when its bound TargetId disappears.
    assert!(
        !app.read(cx, |panel, _| panel.is_drawer_open()),
        "drawer must dismiss immediately when bound TargetId disappears"
    );

    // Attempting to dispatch against the stale TargetId MUST fail and emit zero actions.
    let stale_ran = app.update(cx, |panel, window, cx| {
        panel.dispatch_action_for_target(first_rev, &first_id, ActionId::CopyFile, window, cx)
    });
    assert!(!stale_ran, "stale target ID must never execute");
    assert!(app.dispatched().is_empty());

    // Now open drawer on replaced_id, then edit query (bumping revision) -> stale revision rejected.
    app.press("tab", cx);
    assert!(app.read(cx, |panel, _| panel.is_drawer_open()));
    app.type_text("2", cx);
    assert!(!app.read(cx, |panel, _| panel.is_drawer_open()));
    let old_rev_ran = app.update(cx, |panel, window, cx| {
        panel.dispatch_action_for_target(first_rev, &replaced_id, ActionId::Open, window, cx)
    });
    assert!(!old_rev_ran, "stale revision must never execute");
    assert!(app.dispatched().is_empty());
}

#[gpui_kit::test]
fn enter_shift_enter_shortcuts_and_drawer_share_dispatch_for_all_kinds(cx: &mut TestAppContext) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);
    feed_candidates(&app, "report", &sample_candidates(), cx);

    // Enter -> Open (primary), Shift+Enter -> RevealInFolder (secondary), Ctrl+Shift+C -> CopyPath.
    app.press("enter", cx);
    app.press("shift-enter", cx);
    app.press("ctrl-shift-c", cx);
    app.press("ctrl-shift-f", cx);

    let fired: Vec<ActionId> = app.dispatched().iter().map(|req| req.action).collect();
    assert_eq!(
        fired,
        vec![
            ActionId::Open,
            ActionId::RevealInFolder,
            ActionId::CopyPath,
            ActionId::CopyFile,
        ]
    );

    // Instant answer offers CopyAnswer & CopyEquation through the same drawer & shared dispatch.
    app.clear_dispatched();
    app.update(cx, |panel, window, cx| {
        panel.set_query("= 6 * 7", window, cx);
    });
    let calc_rev = app.revision(cx);
    let answer = evaluate_live("6 * 7").expect("calc answer");
    app.update(cx, |panel, _, cx| {
        let _ = panel.apply_answer(calc_rev, Some(answer), cx);
    });
    app.press("tab", cx);
    app.press("down", cx);
    app.press("enter", cx);

    let answer_calls = app.dispatched();
    assert_eq!(answer_calls.len(), 1);
    assert_eq!(answer_calls[0].action, ActionId::CopyEquation);
    assert!(matches!(answer_calls[0].target, ActionTarget::Answer(_)));
}

#[gpui_kit::test]
fn drawer_fits_narrow_and_desktop_widths_in_light_and_dark_themes(cx: &mut TestAppContext) {
    for choice in [ThemeChoice::Light, ThemeChoice::Dark] {
        for width in [px(390.0), metrics::WIDTH] {
            let app = open_drawer_panel(cx, choice, width, metrics::HEIGHT);
            app.type_text("report", cx);
            feed_candidates(&app, "report", &sample_candidates(), cx);
            app.press("tab", cx);

            let drawer = app
                .bounds("action-drawer", cx)
                .expect("drawer card bounds must exist");
            let first_row = app
                .bounds(("drawer-action", 0usize), cx)
                .expect("first drawer row bounds must exist");
            assert!(
                drawer.origin.x >= px(0.0),
                "drawer left clipped at {width:?}"
            );
            assert!(
                drawer.right() <= width,
                "drawer right {:?} exceeded viewport {width:?}",
                drawer.right()
            );
            assert!(
                drawer.bottom() <= metrics::HEIGHT,
                "drawer bottom {:?} exceeded viewport",
                drawer.bottom()
            );
            assert!(first_row.size.height > px(0.0));
        }
    }
}

#[gpui_kit::test]
fn copy_actions_do_not_write_ui_clipboard_or_announce_success_before_worker_and_surface_queue_full(
    cx: &mut TestAppContext,
) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);
    feed_candidates(&app, "report", &sample_candidates(), cx);

    // CopyPath & CopyFile dispatch to worker without optimistic success notice or UI clipboard write.
    app.press("ctrl-shift-c", cx);
    assert_eq!(
        app.read(cx, |panel, _| panel.notice().map(str::to_owned)),
        None
    );
    assert_eq!(cx.read_from_clipboard(), None);

    // CopyEquation dispatches to worker without touching GPUI clipboard or optimistic notice.
    app.update(cx, |panel, window, cx| {
        panel.set_query("= 6 * 7", window, cx);
    });
    let calc_rev = app.revision(cx);
    let answer = evaluate_live("6 * 7").expect("calc answer");
    app.update(cx, |panel, _, cx| {
        let _ = panel.apply_answer(calc_rev, Some(answer), cx);
    });
    app.press("tab", cx);
    app.press("down", cx);
    app.press("enter", cx);
    assert_eq!(cx.read_from_clipboard(), None);
    assert_eq!(
        app.read(cx, |panel, _| panel.notice().map(str::to_owned)),
        None
    );

    // When the background dispatch queue is full (on_action returns false), surface visible error.
    app.clear_dispatched();
    app.accept_actions.store(false, Ordering::Release);
    app.press("enter", cx);
    assert!(app.dispatched().is_empty());
    assert_eq!(
        app.read(cx, |panel, _| panel.notice().map(str::to_owned))
            .as_deref(),
        Some(l10n::text("action-dispatch-busy").as_str())
    );
}

#[gpui_kit::test]
fn stale_double_click_never_activates_newly_replaced_row_in_same_slot(cx: &mut TestAppContext) {
    let app = open_drawer_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("report", cx);

    let original_id = TargetId::for_path(PathBuf::from("docs/original.md").as_path());
    let original_batch = vec![Candidate {
        id: original_id.clone(),
        section: Section::Files,
        kind: Kind::File,
        title: "original.md".into(),
        detail: "docs".into(),
        keywords: String::new(),
        badge: "MD".into(),
        target: Target::Path(PathBuf::from("docs/original.md")),
    }];
    feed_candidates(&app, "report", &original_batch, cx);
    let rendered_rev = app.revision(cx);

    // Background update replaces slot 0 with a different file before double-click fires.
    let replacement_id = TargetId::for_path(PathBuf::from("docs/replacement.md").as_path());
    let replacement_batch = vec![Candidate {
        id: replacement_id.clone(),
        section: Section::Files,
        kind: Kind::File,
        title: "replacement.md".into(),
        detail: "docs".into(),
        keywords: String::new(),
        badge: "MD".into(),
        target: Target::Path(PathBuf::from("docs/replacement.md")),
    }];
    feed_candidates(&app, "report", &replacement_batch, cx);
    app.clear_dispatched();

    let accepted = app.update(cx, |panel, window, cx| {
        panel.handle_row_click(
            RowClickTarget {
                slot_index: 0,
                revision: rendered_rev,
                target_id: original_id,
            },
            2,
            window,
            cx,
        )
    });
    assert!(
        !accepted,
        "double-click bound to replaced row ID must be rejected"
    );
    assert!(
        app.dispatched().is_empty(),
        "stale slot double-click must never activate the replacement row"
    );

    // Now advance revision and replay a double-click with the stale revision -> also rejected.
    app.type_text("2", cx);
    let stale_rev_accepted = app.update(cx, |panel, window, cx| {
        panel.handle_row_click(
            RowClickTarget {
                slot_index: 0,
                revision: rendered_rev,
                target_id: replacement_id,
            },
            2,
            window,
            cx,
        )
    });
    assert!(!stale_rev_accepted);
    assert!(app.dispatched().is_empty());
}
