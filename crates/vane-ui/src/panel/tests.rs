//! Headless GPUI tests for the Vane search panel (`cargo test --locked -p vane-ui panel`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, App, Bounds, ElementId, Entity, Pixels, Point, TestAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};
use vane_core::instant::evaluate_live;
use vane_core::query::{Command, Revision, Scope, TargetId, WindowId, WindowTarget};
use vane_core::rank::{
    Candidate, Found, Kind, Launch, MatchRange, SOURCE_CAP, Section, Target, rank_candidates,
};

use super::list::safe_byte_ranges;
use super::{Panel, PanelConfig, PanelEvent, PanelStatus, init};
use crate::l10n;
use crate::summon::{PanelUpdate, apply_panel_update};
use crate::theme::{
    Appearance, BackdropPreference, Mode, SystemAccessibility, ThemeChoice, VaneTheme, metrics,
    prepare_theme,
};

struct Harness {
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    events: Rc<RefCell<Vec<PanelEvent>>>,
    copied: Arc<Mutex<Vec<(Revision, String)>>>,
    activated: Arc<Mutex<Vec<(Revision, TargetId, bool)>>>,
}

fn open_panel(
    cx: &mut TestAppContext,
    choice: ThemeChoice,
    width: Pixels,
    height: Pixels,
) -> Harness {
    let appearance = Appearance {
        choice,
        backdrop: BackdropPreference::Opaque,
        user_reduce_motion: true,
        accessibility: SystemAccessibility::default(),
    };
    let copied: Arc<Mutex<Vec<(Revision, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let activated: Arc<Mutex<Vec<(Revision, TargetId, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let events: Rc<RefCell<Vec<PanelEvent>>> = Rc::default();

    let copy_sink = Arc::clone(&copied);
    let act_sink = Arc::clone(&activated);
    let config = PanelConfig {
        appearance,
        status: PanelStatus::IndexReady { files: 42_500 },
        on_query: None,
        on_copy_answer: Some(Arc::new(move |rev, text| {
            copy_sink
                .lock()
                .expect("copy lock")
                .push((rev, text.to_owned()));
        })),
        on_activate: Some(Arc::new(move |rev, id, _target, secondary| {
            act_sink
                .lock()
                .expect("activate lock")
                .push((rev, id.clone(), secondary));
        })),
        on_action: None,
        on_preview_request: None,
        on_open_settings: None,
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
        .expect("open panel test window");
        cx.subscribe(&panel, move |_, event: &PanelEvent, _| {
            seen_events.borrow_mut().push(event.clone());
        })
        .detach();
        (window, panel)
    });

    let harness = Harness {
        window,
        panel,
        events,
        copied,
        activated,
    };
    harness.settle(cx);
    harness
}

impl Harness {
    fn with<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| act(window, cx))
            .expect("update panel window")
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

    fn double_click(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) {
        let id = id.into();
        self.with(cx, |window, cx| window.double_click(id, cx));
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
        self.with(cx, |_window, cx| {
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

    fn selected_attr(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) -> Option<bool> {
        let id = id.into();
        self.with(cx, |window, _| {
            window.try_find(id).and_then(|snap| snap.selected())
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

    fn clipboard(&self, cx: &mut TestAppContext) -> Option<String> {
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    fn copied_answers(&self) -> Vec<(Revision, String)> {
        self.copied.lock().expect("copy lock").clone()
    }

    fn activated_items(&self) -> Vec<(Revision, TargetId, bool)> {
        self.activated.lock().expect("activate lock").clone()
    }

    fn events(&self) -> Vec<PanelEvent> {
        self.events.borrow().clone()
    }
}

fn sample_candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            id: TargetId::for_app("notes"),
            section: Section::Apps,
            kind: Kind::App,
            title: "Notes".to_owned(),
            detail: "Markdown editor".to_owned(),
            keywords: "editor markdown".to_owned(),
            badge: "App".to_owned(),
            target: Target::App(Launch::AppUserModelId("Vane.Notes".to_owned())),
        },
        Candidate {
            id: TargetId::for_path(PathBuf::from("docs/notes-q4.md").as_path()),
            section: Section::Files,
            kind: Kind::File,
            title: "notes-q4.md".to_owned(),
            detail: "docs/reports".to_owned(),
            keywords: String::new(),
            badge: "4 KB".to_owned(),
            target: Target::Path(PathBuf::from("docs/notes-q4.md")),
        },
        Candidate {
            id: TargetId::for_path(PathBuf::from("workspace/notes").as_path()),
            section: Section::Folders,
            kind: Kind::Folder,
            title: "notes".to_owned(),
            detail: "workspace".to_owned(),
            keywords: String::new(),
            badge: "Folder".to_owned(),
            target: Target::Path(PathBuf::from("workspace/notes")),
        },
        Candidate {
            id: TargetId::for_window(WindowId(77)),
            section: Section::Windows,
            kind: Kind::Window,
            title: "Notes — Scratchpad".to_owned(),
            detail: "notes.exe".to_owned(),
            keywords: String::new(),
            badge: "Window".to_owned(),
            target: Target::Window(WindowTarget::from_hwnd(WindowId(77))),
        },
        Candidate {
            id: TargetId::for_command(Command::CycleTheme),
            section: Section::Actions,
            kind: Kind::Action,
            title: "Cycle Theme".to_owned(),
            detail: "Switch light or dark palette".to_owned(),
            keywords: "notes theme dark light".to_owned(),
            badge: "Action".to_owned(),
            target: Target::Command(Command::CycleTheme),
        },
    ]
}

fn many_file_candidates(count: usize) -> Vec<Candidate> {
    (0..count)
        .map(|i| {
            let name = format!("report-{i:02}.md");
            Candidate {
                id: TargetId::for_path(PathBuf::from(format!("docs/{name}")).as_path()),
                section: Section::Files,
                kind: Kind::File,
                title: name.clone(),
                detail: format!("docs/archive/2026/quarter-{}", (i % 4) + 1),
                keywords: String::new(),
                badge: format!("{} KB", i + 1),
                target: Target::Path(PathBuf::from(format!("docs/{name}"))),
            }
        })
        .collect()
}

#[gpui_kit::test]
fn panel_dark_and_light_themes_render_rows_and_instant_answer(cx: &mut TestAppContext) {
    for (choice, expected_mode) in [
        (ThemeChoice::Light, Mode::Light),
        (ThemeChoice::Dark, Mode::Dark),
    ] {
        let app = open_panel(cx, choice, metrics::WIDTH, metrics::HEIGHT);
        let active = cx.read(VaneTheme::get);
        assert_eq!(active.mode, expected_mode);

        app.type_text("1920 * 1080 / 16", cx);
        let rev = app.revision(cx);
        let answer = evaluate_live("1920 * 1080 / 16").expect("calc answer");
        let mut found = rank_candidates("1920", &sample_candidates(), &[], SOURCE_CAP);
        found.answer = Some(answer);

        assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));
        let answer_bounds = app
            .bounds("answer", cx)
            .expect("instant answer card should render");
        assert!(answer_bounds.size.width > px(0.0));
        assert!(answer_bounds.size.height > px(0.0));
        assert_eq!(
            app.label("answer", cx).as_deref(),
            Some("1920 * 1080 / 16 = 129,600")
        );
        assert_eq!(app.selected_attr("answer", cx), Some(true));
    }
}

#[gpui_kit::test]
fn panel_early_rows_render_from_vane_core_ranked_results(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("notes", cx);
    let rev = app.revision(cx);

    // First early streaming batch: only Apps arrived so far.
    let early_candidates = vec![sample_candidates()[0].clone()];
    let early_found = rank_candidates("notes", &early_candidates, &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, early_found, cx)));

    assert_eq!(app.label(("row", 0usize), cx).as_deref(), Some("Notes"));
    assert_eq!(app.selected_attr(("row", 0usize), cx), Some(true));
    let first_ranges = app.read(cx, |panel, _| {
        panel.results().groups[0].items[0].match_ranges.clone()
    });
    assert!(
        !first_ranges.is_empty(),
        "ranked item must carry highlight match_ranges"
    );

    // Second streaming batch: full candidates arrive for the same revision.
    let full_found = rank_candidates("notes", &sample_candidates(), &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, full_found, cx)));
    assert!(app.bounds(("row", 0usize), cx).is_some());
    assert!(app.bounds(("row", 1usize), cx).is_some());
    assert!(app.bounds(("row", 2usize), cx).is_some());
}

#[gpui_kit::test]
fn panel_arrow_page_home_end_navigation_keeps_input_focus(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Light, metrics::WIDTH, metrics::HEIGHT);
    app.click("scope-files", cx);
    app.type_text("report", cx);
    let rev = app.revision(cx);
    let found = rank_candidates("report", &many_file_candidates(24), &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));
    assert_eq!(app.read(cx, |p, _| p.results().len()), 24);

    assert!(app.is_input_focused(cx), "input starts focused");
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 0);
    assert_eq!(app.selected_attr(("row", 0usize), cx), Some(true));

    app.press("down", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 1);
    assert_eq!(app.selected_attr(("row", 1usize), cx), Some(true));
    assert_eq!(app.selected_attr(("row", 0usize), cx), Some(false));
    assert!(
        app.is_input_focused(cx),
        "Down arrow must keep text input focus"
    );

    app.press("pagedown", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 9);
    assert!(
        app.is_input_focused(cx),
        "PageDown must keep text input focus"
    );

    app.press("end", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 23);
    assert!(app.is_input_focused(cx), "End must keep text input focus");

    app.press("pageup", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 15);
    assert!(
        app.is_input_focused(cx),
        "PageUp must keep text input focus"
    );

    app.press("up", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 14);
    assert!(
        app.is_input_focused(cx),
        "Up arrow must keep text input focus"
    );

    // Pressing Enter activates the selected row while preserving input focus.
    let expected_id = app
        .read(cx, |p, _| p.selected_target().cloned())
        .expect("selected row target id");
    app.press("enter", cx);
    assert_eq!(app.activated_items(), vec![(rev, expected_id, false)]);
    assert!(
        app.is_input_focused(cx),
        "Enter on row must keep text input focus"
    );

    app.press("home", cx);
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), 0);
    assert!(app.is_input_focused(cx), "Home must keep text input focus");

    // Typing immediately after arrow navigation edits the search field directly.
    app.type_text("-0", cx);
    assert_eq!(app.query(cx), "report-0");
    assert!(app.is_input_focused(cx));
}

#[gpui_kit::test]
fn panel_visible_selection_tracks_stable_target_id(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("notes", cx);
    let rev = app.revision(cx);

    let initial = rank_candidates("notes", &sample_candidates()[1..], &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, initial, cx)));

    // Move selection to `notes-q4.md`.
    let target_file = TargetId::for_path(PathBuf::from("docs/notes-q4.md").as_path());
    let file_slot = app
        .read(cx, |p, _| p.results().index_of(&target_file))
        .expect("file row exists");
    for _ in 0..file_slot {
        app.press("down", cx);
    }
    assert_eq!(
        app.read(cx, |p, _| p.selected_target().cloned()),
        Some(target_file.clone())
    );
    assert_eq!(app.selected_attr(("row", file_slot), cx), Some(true));

    // Stream an additional higher-priority Apps hit for the same revision, shifting slots down.
    let updated = rank_candidates("notes", &sample_candidates(), &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, updated, cx)));

    let new_slot = app
        .read(cx, |p, _| p.results().index_of(&target_file))
        .expect("target still present after streaming update");
    assert_eq!(
        app.read(cx, |p, _| p.selected_target().cloned()),
        Some(target_file.clone()),
        "selection must follow stable TargetId when rows shift"
    );
    assert_eq!(app.read(cx, |p, _| p.selected_slot()), new_slot);
    assert_eq!(app.selected_attr(("row", new_slot), cx), Some(true));

    // Switch scope to Files: selection must stay on the same TargetId and keep input focus.
    app.click("scope-files", cx);
    assert_eq!(
        app.read(cx, |p, _| p.selected_target().cloned()),
        Some(target_file)
    );
    assert!(app.is_input_focused(cx));
}

#[gpui_kit::test]
fn panel_narrow_width_layout_has_positive_unclipped_bounds(cx: &mut TestAppContext) {
    let narrow_w = px(390.0);
    let narrow_h = px(520.0);
    let app = open_panel(cx, ThemeChoice::Light, narrow_w, narrow_h);
    app.type_text("= 45 km to mi", cx);
    let rev = app.revision(cx);
    let answer = evaluate_live("45 km to mi").expect("unit conversion answer");
    let mut found = rank_candidates("notes", &sample_candidates(), &[], SOURCE_CAP);
    found.answer = Some(answer);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

    let panel_bounds = app.bounds("vane-panel", cx).expect("panel bounds");
    assert_eq!(panel_bounds.size.width, narrow_w);
    assert_eq!(panel_bounds.size.height, narrow_h);

    for id in [
        "panel-header",
        "scopes",
        "scope-all",
        "scope-files",
        "scope-apps",
        "scope-content",
        "scope-windows",
        "scope-actions",
        "results",
        "answer",
        "panel-footer",
    ] {
        let bounds = app
            .bounds(id, cx)
            .unwrap_or_else(|| panic!("expected rendered bounds for `{id}`"));
        assert!(
            bounds.size.width > px(0.0) && bounds.size.height > px(0.0),
            "`{id}` must have positive bounds at narrow width: {bounds:?}"
        );
        assert!(
            bounds.origin.x >= panel_bounds.origin.x
                && bounds.origin.x + bounds.size.width
                    <= panel_bounds.origin.x + panel_bounds.size.width + px(1.0),
            "`{id}` overflows narrow viewport horizontally: {bounds:?} vs {panel_bounds:?}"
        );
        assert!(
            bounds.origin.y >= panel_bounds.origin.y
                && bounds.origin.y + bounds.size.height
                    <= panel_bounds.origin.y + panel_bounds.size.height + px(1.0),
            "`{id}` overflows narrow viewport vertically: {bounds:?} vs {panel_bounds:?}"
        );
    }
}

#[gpui_kit::test]
fn panel_instant_answer_enter_copies_current_and_refuses_superseded(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("= 1920 * 1080 / 16", cx);
    let rev1 = app.revision(cx);
    let answer1 = evaluate_live("1920 * 1080 / 16").expect("rev1 answer");
    assert!(app.update(cx, |panel, _, cx| panel.apply_answer(
        rev1,
        Some(answer1),
        cx
    )));
    assert!(app.read(cx, |p, _| p.is_answer_current()));

    // Enter dispatches the current-revision answer copy off the UI thread (no GPUI clipboard write
    // and no optimistic pre-worker success notice).
    app.press("enter", cx);
    assert_eq!(
        app.clipboard(cx),
        None,
        "UI thread must never write to clipboard directly; worker is sole writer"
    );
    assert_eq!(app.copied_answers(), vec![(rev1, "129600".to_owned())]);
    assert_eq!(
        app.label("footer-notice", cx),
        None,
        "UI must not announce copy success before worker returns DispatchOutcome::Copied"
    );

    // Worker confirmation surfaces the localized notice cleanly.
    app.update(cx, |panel, _, cx| {
        panel.show_notice(l10n::text("answer-copied"), cx);
    });
    assert_eq!(
        app.label("footer-notice", cx).as_deref(),
        Some(l10n::text("answer-copied").as_str())
    );

    // User edits the query -> revision advances to rev2; rev1 answer is now superseded!
    app.type_text(" + 400", cx);
    let rev2 = app.revision(cx);
    assert!(rev2 > rev1);
    assert!(
        !app.read(cx, |p, _| p.is_answer_current()),
        "older answer must be marked superseded once query revision advances"
    );

    // Enter, double-click, and explicit revision copy MUST ALL refuse the superseded rev1 answer.
    app.press("enter", cx);
    app.double_click("answer", cx);
    let direct_copy = app.update(cx, |panel, _, cx| panel.copy_answer_for_revision(rev1, cx));
    assert!(!direct_copy, "explicit copy for older revision must fail");
    assert_eq!(
        app.copied_answers().len(),
        1,
        "superseded answer must never trigger copy sink"
    );
    assert_eq!(app.clipboard(cx), None);

    // A late answer arriving for stale rev1 must be rejected.
    let stale_late = evaluate_live("1 + 1").expect("stale answer");
    assert!(
        !app.update(cx, |panel, _, cx| panel.apply_answer(
            rev1,
            Some(stale_late),
            cx
        )),
        "stale older revision answer must be dropped"
    );
    app.press("enter", cx);
    assert_eq!(app.copied_answers().len(), 1);

    // Fresh rev2 answer arrives -> Enter now dispatches rev2's value.
    let answer2 = evaluate_live("1920 * 1080 / 16 + 400").expect("rev2 answer");
    assert!(app.update(cx, |panel, _, cx| panel.apply_answer(
        rev2,
        Some(answer2),
        cx
    )));
    assert!(app.read(cx, |p, _| p.is_answer_current()));

    app.press("enter", cx);
    assert_eq!(app.clipboard(cx), None);
    assert_eq!(
        app.copied_answers(),
        vec![(rev1, "129600".to_owned()), (rev2, "130000".to_owned()),]
    );
}

#[gpui_kit::test]
fn panel_escape_ladder(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Light, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("notes", cx);
    app.click("scope-files", cx);
    assert_eq!(app.read(cx, |p, _| p.scope()), Scope::Files);

    // First Escape clears query and resets scope to All without dismissing.
    app.press("escape", cx);
    assert_eq!(app.query(cx), "");
    assert_eq!(app.read(cx, |p, _| p.scope()), Scope::All);
    assert!(
        !app.events().contains(&PanelEvent::Dismiss),
        "first escape clears query/scope instead of dismissing"
    );

    // Second Escape on empty All scope emits Dismiss.
    app.press("escape", cx);
    assert!(app.events().contains(&PanelEvent::Dismiss));

    // Verify highlight range validation never panics on bad or non-boundary inputs.
    let unicode = "Café 東京";
    let ranges = vec![
        MatchRange {
            chars: 0..4,
            bytes: 0..5,
        },
        MatchRange {
            chars: 4..5,
            bytes: 4..6, // invalid overlapping + non-boundary
        },
        MatchRange {
            chars: 5..7,
            bytes: 6..12,
        },
        MatchRange {
            chars: 0..99,
            bytes: 0..999, // out of bounds
        },
    ];
    let safe = safe_byte_ranges(unicode, &ranges);
    assert_eq!(safe, vec![0..5, 6..12]);
}

/// Deliver `found` to the panel through the same `PanelUpdate` path the resident pump uses.
fn deliver_results(app: &Harness, rev: Revision, found: &Found, cx: &mut TestAppContext) {
    let panel = app.panel.clone();
    let update = PanelUpdate::Found {
        revision: rev,
        found: found.clone(),
    };
    cx.update(|cx| apply_panel_update(&panel, update, cx));
    app.settle(cx);
}

#[gpui_kit::test]
fn scope_tab_counts_populate_and_update_as_results_arrive(cx: &mut TestAppContext) {
    let app = open_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("notes", cx);
    let rev = app.revision(cx);

    let all = sample_candidates();
    let early = rank_candidates("notes", &all[..1], &[], SOURCE_CAP);
    let full = rank_candidates("notes", &all, &[], SOURCE_CAP);
    let early_files = early.folders.len() + early.files.len();
    let full_files = full.folders.len() + full.files.len();
    assert!(
        early.apps.len() == 1 && early_files == 0,
        "fixture: first batch carries only an app"
    );
    assert!(
        full_files > 0 && !full.windows.is_empty() && !full.actions.is_empty(),
        "fixture: full batch carries files, windows and actions"
    );

    deliver_results(&app, rev, &early, cx);
    let mut label = |scope| app.read(cx, |panel, _| panel.scope_count_label(scope));
    assert_eq!(label(Scope::Apps).as_deref(), Some("1"));
    assert_eq!(label(Scope::Files).as_deref(), Some("0"));

    deliver_results(&app, rev, &full, cx);
    let mut label = |scope| app.read(cx, |panel, _| panel.scope_count_label(scope));
    assert_eq!(label(Scope::Apps), Some(full.apps.len().to_string()));
    assert_eq!(label(Scope::Files), Some(full_files.to_string()));
    assert_eq!(label(Scope::Windows), Some(full.windows.len().to_string()));
    assert_eq!(label(Scope::Actions), Some(full.actions.len().to_string()));
    assert_ne!(label(Scope::Files).as_deref(), Some("0"));
}

#[gpui_kit::test]
fn hiding_releases_search_rows_and_drops_late_results_for_the_closed_session(
    cx: &mut TestAppContext,
) {
    let app = open_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("notes", cx);
    let rev = app.revision(cx);
    let found = rank_candidates("notes", &sample_candidates(), &[], SOURCE_CAP);
    deliver_results(&app, rev, &found, cx);
    assert!(app.read(cx, |panel, _| !panel.results().is_empty()));
    assert_eq!(
        app.read(cx, |panel, _| panel.scope_count_label(Scope::Apps)),
        Some(found.apps.len().to_string())
    );

    app.update(cx, |panel, _, cx| panel.on_hide(cx));
    assert!(
        app.read(cx, |panel, _| panel.results().is_empty()),
        "hiding must release the composed result rows"
    );
    assert_eq!(
        app.read(cx, |panel, _| panel.scope_count_label(Scope::Apps)),
        Some("0".to_owned()),
        "hiding must release the unscoped rows behind the scope counters"
    );

    deliver_results(&app, rev, &found, cx);
    assert!(
        app.read(cx, |panel, _| panel.results().is_empty()),
        "a straggling update from the closed session must not repopulate the hidden panel"
    );
}
