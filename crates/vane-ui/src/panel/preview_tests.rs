//! Headless GPUI tests for the 58:42 Precision Split preview pane
//! (`cargo test --locked -p vane-ui preview_pane`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, App, Bounds, ElementId, Entity, Pixels, Point, TestAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};
use vane_core::instant::evaluate_live;
use vane_core::query::TargetId;
use vane_core::rank::{
    Candidate, Kind, MatchRange, SOURCE_CAP, Section, Target, match_ranges_for, rank_candidates,
};

use super::preview::{
    PreviewBody, PreviewData, PreviewDetail, PreviewDetailKey, PreviewItemKind, PreviewLine,
    PreviewNotice, PreviewReply, PreviewRequest, PreviewValue, crumbs, middle_path,
};
use super::{Panel, PanelConfig, PanelStatus, init};
use crate::l10n;
use crate::theme::{
    Appearance, BackdropPreference, Mode, SystemAccessibility, ThemeChoice, VaneTheme, metrics,
    prepare_theme,
};

struct PreviewHarness {
    window: AnyWindowHandle,
    panel: Entity<Panel>,
    requests: Arc<Mutex<Vec<PreviewRequest>>>,
}

fn open_preview_panel(
    cx: &mut TestAppContext,
    choice: ThemeChoice,
    width: Pixels,
    height: Pixels,
) -> PreviewHarness {
    let appearance = Appearance {
        choice,
        backdrop: BackdropPreference::Opaque,
        user_reduce_motion: true,
        accessibility: SystemAccessibility::default(),
    };
    let requests: Arc<Mutex<Vec<PreviewRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let req_sink = Arc::clone(&requests);
    let config = PanelConfig {
        appearance,
        status: PanelStatus::Ready,
        on_preview_request: Some(Arc::new(move |req| {
            req_sink.lock().expect("preview request lock").push(req);
        })),
        ..PanelConfig::default()
    };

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
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Panel::new(config, window, cx))
        })
        .expect("open preview test window")
    });

    let harness = PreviewHarness {
        window,
        panel,
        requests,
    };
    harness.settle(cx);
    harness
}

impl PreviewHarness {
    fn with<R>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| act(window, cx))
            .expect("update preview test window")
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

    fn requests(&self) -> Vec<PreviewRequest> {
        self.requests.lock().expect("preview request lock").clone()
    }
}

fn file_candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            id: TargetId::for_path(PathBuf::from("docs/alpha.md").as_path()),
            section: Section::Files,
            kind: Kind::File,
            title: "alpha.md".to_owned(),
            detail: "docs".to_owned(),
            keywords: String::new(),
            badge: "2 KB".to_owned(),
            target: Target::Path(PathBuf::from("docs/alpha.md")),
        },
        Candidate {
            id: TargetId::for_path(PathBuf::from("docs/beta.rs").as_path()),
            section: Section::Files,
            kind: Kind::File,
            title: "beta.rs".to_owned(),
            detail: "docs".to_owned(),
            keywords: String::new(),
            badge: "6 KB".to_owned(),
            target: Target::Path(PathBuf::from("docs/beta.rs")),
        },
    ]
}

fn sample_text_preview(body: &str) -> PreviewData {
    PreviewData {
        body: PreviewBody::Text {
            lines: vec![PreviewLine {
                number: 1,
                text: body.to_owned(),
                highlight_ranges: Vec::new(),
            }],
            highlight_line: None,
            truncated: false,
        },
        details: vec![
            PreviewDetail {
                key: PreviewDetailKey::Type,
                value: PreviewValue::FileExtension("MD".to_owned()),
            },
            PreviewDetail {
                key: PreviewDetailKey::Location,
                value: PreviewValue::Path("docs/reports".to_owned()),
            },
        ],
    }
}

#[gpui_kit::test]
fn preview_pane_renders_58_42_split_in_dark_and_light_themes(cx: &mut TestAppContext) {
    for (choice, expected_mode) in [
        (ThemeChoice::Light, Mode::Light),
        (ThemeChoice::Dark, Mode::Dark),
    ] {
        let app = open_preview_panel(cx, choice, metrics::WIDTH, metrics::HEIGHT);
        assert_eq!(cx.read(VaneTheme::get).mode, expected_mode);

        app.type_text("a", cx);
        let rev = app.read(cx, |p, _| p.revision());
        let found = rank_candidates("a", &file_candidates(), &[], SOURCE_CAP);
        assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

        let split = app.bounds("split-body", cx).expect("split body bounds");
        let list_bounds = app.bounds("results", cx).expect("results list bounds");
        let preview_bounds = app.bounds("preview", cx).expect("preview pane bounds");

        assert!(list_bounds.size.width > px(0.0));
        assert!(preview_bounds.size.width > px(0.0));
        assert!(
            preview_bounds.origin.x >= list_bounds.origin.x + list_bounds.size.width - px(1.0),
            "preview pane must sit to the right of the result list"
        );

        let list_share = f32::from(list_bounds.size.width) / f32::from(split.size.width);
        let preview_share = f32::from(preview_bounds.size.width) / f32::from(split.size.width);
        assert!(
            (0.56..=0.60).contains(&list_share),
            "list share should be ~58%, got {list_share:.3}"
        );
        assert!(
            (0.40..=0.44).contains(&preview_share),
            "preview share should be ~42%, got {preview_share:.3}"
        );
    }
}

#[gpui_kit::test]
fn preview_pane_empty_selection_and_instant_answer_states(cx: &mut TestAppContext) {
    let app = open_preview_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);

    // No selection / empty results renders calm empty preview state.
    let empty_bounds = app
        .bounds("preview-empty", cx)
        .expect("empty preview state must render when no results are selected");
    assert!(empty_bounds.size.width > px(0.0));
    assert_eq!(
        app.label("preview-empty", cx).as_deref(),
        Some(l10n::text("preview-empty-title").as_str())
    );

    // Selecting an instant answer renders the answer preview card.
    app.type_text("= 1920 * 1080 / 16", cx);
    let rev = app.read(cx, |p, _| p.revision());
    let answer = evaluate_live("1920 * 1080 / 16").expect("calc answer");
    assert!(app.update(cx, |panel, _, cx| panel.apply_answer(rev, Some(answer), cx)));
    assert!(app.bounds("preview-empty", cx).is_none());
    let answer_bounds = app
        .bounds("preview-answer", cx)
        .expect("answer preview should render when instant answer is selected");
    assert!(answer_bounds.size.width > px(0.0));
    assert_eq!(
        app.label("preview-answer", cx).as_deref(),
        Some("1920 * 1080 / 16 = 129,600")
    );
}

#[gpui_kit::test]
fn preview_pane_drops_stale_reply_for_older_revision_or_target_id(cx: &mut TestAppContext) {
    let app = open_preview_panel(cx, ThemeChoice::Light, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("a", cx);
    let rev = app.read(cx, |p, _| p.revision());
    let found = rank_candidates("a", &file_candidates(), &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

    let first_rev = app.read(cx, |p, _| p.preview_revision());
    let first_id = app
        .read(cx, |p, _| p.preview_target().cloned())
        .expect("first selected target");

    // Arrow down to second result before first preview reply arrives.
    app.press("down", cx);
    let second_rev = app.read(cx, |p, _| p.preview_revision());
    let second_id = app
        .read(cx, |p, _| p.preview_target().cloned())
        .expect("second selected target");
    assert!(second_rev > first_rev);
    assert_ne!(second_id, first_id);

    // Late reply for older (first_rev, first_id) MUST be dropped.
    let stale_reply = PreviewReply {
        revision: first_rev,
        target_id: first_id.clone(),
        data: sample_text_preview("stale alpha content"),
    };
    assert!(
        !app.update(cx, |panel, _, cx| panel.apply_preview(stale_reply, cx)),
        "stale older preview reply must be rejected"
    );
    assert!(app.read(cx, |p, _| p.preview_data().is_none()));

    // Mismatched TargetId with current revision MUST also be dropped.
    let wrong_target = PreviewReply {
        revision: second_rev,
        target_id: first_id,
        data: sample_text_preview("wrong target"),
    };
    assert!(
        !app.update(cx, |panel, _, cx| panel.apply_preview(wrong_target, cx)),
        "reply for wrong target_id must be rejected"
    );
    assert!(app.read(cx, |p, _| p.preview_data().is_none()));

    // Matching (second_rev, second_id) reply applies cleanly.
    let valid_reply = PreviewReply {
        revision: second_rev,
        target_id: second_id,
        data: sample_text_preview("fn beta() {}"),
    };
    assert!(app.update(cx, |panel, _, cx| panel.apply_preview(valid_reply, cx)));
    assert!(app.read(cx, |p, _| p.preview_data().is_some()));
    assert!(app.bounds("preview-loading", cx).is_none());
    assert!(app.bounds("preview-body", cx).is_some());
}

#[gpui_kit::test]
fn preview_pane_highlights_rg_context_line_and_spans(cx: &mut TestAppContext) {
    for choice in [ThemeChoice::Dark, ThemeChoice::Light] {
        let app = open_preview_panel(cx, choice, metrics::WIDTH, metrics::HEIGHT);
        app.type_text("rg: needle", cx);
        let rev = app.read(cx, |p, _| p.revision());

        let path = PathBuf::from("src/engine.rs");
        let matched_text = "    let found = find_needle(query);";
        let ranges = match_ranges_for(matched_text, &[21, 22, 23, 24, 25, 26]);
        let item = vane_core::rank::Item {
            id: TargetId::for_line(&path, 42),
            kind: Kind::Line,
            title: "let found = find_needle(query);".to_owned(),
            detail: "engine.rs:42 · src".to_owned(),
            matches: vec![17, 18, 19, 20, 21, 22],
            match_ranges: match_ranges_for(
                "let found = find_needle(query);",
                &[17, 18, 19, 20, 21, 22],
            ),
            badge: "L42".to_owned(),
            score: 100,
            target: Target::Line {
                path: path.clone(),
                line: 42,
                text: matched_text.to_owned(),
            },
        };
        let mut found = vane_core::rank::Found::default();
        found.lines.push(item);
        assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

        let preview_rev = app.read(cx, |p, _| p.preview_revision());
        let target_id = TargetId::for_line(&path, 42);
        let reply = PreviewReply {
            revision: preview_rev,
            target_id,
            data: PreviewData {
                body: PreviewBody::Text {
                    lines: vec![
                        PreviewLine {
                            number: 41,
                            text: "fn search(query: &str) {".to_owned(),
                            highlight_ranges: Vec::new(),
                        },
                        PreviewLine {
                            number: 42,
                            text: matched_text.to_owned(),
                            highlight_ranges: ranges,
                        },
                        PreviewLine {
                            number: 43,
                            text: "    found".to_owned(),
                            highlight_ranges: Vec::new(),
                        },
                    ],
                    highlight_line: Some(42),
                    truncated: false,
                },
                details: vec![
                    PreviewDetail {
                        key: PreviewDetailKey::Type,
                        value: PreviewValue::FileExtension("RS".to_owned()),
                    },
                    PreviewDetail {
                        key: PreviewDetailKey::Line,
                        value: PreviewValue::Count(42),
                    },
                ],
            },
        };
        assert!(app.update(cx, |panel, _, cx| panel.apply_preview(reply, cx)));

        let highlight_bounds = app
            .bounds("preview-highlight-line", cx)
            .expect("rg highlight line must render");
        assert!(highlight_bounds.size.width > px(0.0));
        assert!(highlight_bounds.size.height > px(0.0));
        assert_eq!(
            app.label("preview-highlight-line", cx).as_deref(),
            Some(matched_text)
        );
    }
}

#[gpui_kit::test]
fn preview_pane_releases_held_buffer_on_selection_change_and_hide(cx: &mut TestAppContext) {
    let app = open_preview_panel(cx, ThemeChoice::Dark, metrics::WIDTH, metrics::HEIGHT);
    app.type_text("a", cx);
    let rev = app.read(cx, |p, _| p.revision());
    let found = rank_candidates("a", &file_candidates(), &[], SOURCE_CAP);
    assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

    let rev_a = app.read(cx, |p, _| p.preview_revision());
    let id_a = app
        .read(cx, |p, _| p.preview_target().cloned())
        .expect("item A selected");
    let big_payload = "x".repeat(4_096);
    assert!(app.update(cx, |panel, _, cx| {
        panel.apply_preview(
            PreviewReply {
                revision: rev_a,
                target_id: id_a,
                data: sample_text_preview(&big_payload),
            },
            cx,
        )
    }));
    assert!(app.read(cx, |p, _| p.held_preview_bytes()) >= 4_096);

    // Moving selection to item B releases item A's held buffer immediately.
    app.press("down", cx);
    assert_eq!(
        app.read(cx, |p, _| p.held_preview_bytes()),
        0,
        "selection change must immediately release previous preview buffer"
    );
    assert!(app.read(cx, |p, _| p.preview_data().is_none()));

    // Populate item B's preview buffer, then hide the panel -> buffer drops to 0 immediately.
    let rev_b = app.read(cx, |p, _| p.preview_revision());
    let id_b = app
        .read(cx, |p, _| p.preview_target().cloned())
        .expect("item B selected");
    assert!(app.update(cx, |panel, _, cx| {
        panel.apply_preview(
            PreviewReply {
                revision: rev_b,
                target_id: id_b.clone(),
                data: sample_text_preview(&big_payload),
            },
            cx,
        )
    }));
    assert!(app.read(cx, |p, _| p.held_preview_bytes()) >= 4_096);

    app.update(cx, |panel, _, cx| panel.on_hide(cx));
    assert_eq!(
        app.read(cx, |p, _| p.held_preview_bytes()),
        0,
        "hiding panel must release held preview buffers immediately"
    );
    assert!(app.read(cx, |p, _| p.preview_data().is_none()));
    assert!(matches!(
        app.requests().last(),
        Some(PreviewRequest::Clear { .. })
    ));

    // Late reply arriving after hide MUST be dropped so hidden RAM stays quiet.
    assert!(
        !app.update(cx, |panel, _, cx| {
            panel.apply_preview(
                PreviewReply {
                    revision: rev_b,
                    target_id: id_b,
                    data: sample_text_preview(&big_payload),
                },
                cx,
            )
        }),
        "late reply after panel hide must be rejected"
    );
    assert_eq!(app.read(cx, |p, _| p.held_preview_bytes()), 0);
}

#[gpui_kit::test]
fn preview_pane_narrow_width_collapses_and_toggles_without_clipping(cx: &mut TestAppContext) {
    let narrow_w = px(390.0);
    let narrow_h = px(520.0);
    for choice in [ThemeChoice::Light, ThemeChoice::Dark] {
        let app = open_preview_panel(cx, choice, narrow_w, narrow_h);
        app.type_text("a", cx);
        let rev = app.read(cx, |p, _| p.revision());
        let found = rank_candidates("a", &file_candidates(), &[], SOURCE_CAP);
        assert!(app.update(cx, |panel, _, cx| panel.apply_found(rev, found, cx)));

        let preview_rev = app.read(cx, |p, _| p.preview_revision());
        let target_id = app
            .read(cx, |p, _| p.preview_target().cloned())
            .expect("selected item");
        assert!(app.update(cx, |panel, _, cx| {
            panel.apply_preview(
                PreviewReply {
                    revision: preview_rev,
                    target_id,
                    data: PreviewData {
                        body: PreviewBody::Notice(PreviewNotice::ImageDeferred),
                        details: vec![PreviewDetail {
                            key: PreviewDetailKey::Type,
                            value: PreviewValue::Kind(PreviewItemKind::Image),
                        }],
                    },
                },
                cx,
            )
        }));

        let panel_bounds = app.bounds("vane-panel", cx).expect("panel bounds");

        // Collapsed by default at 390 px: list visible, preview hidden, toggle button visible.
        assert!(app.bounds("results", cx).is_some());
        assert!(app.bounds("preview", cx).is_none());
        let toggle_bounds = app
            .bounds("preview-toggle", cx)
            .expect("narrow footer preview toggle must render");
        assert!(
            toggle_bounds.size.width > px(0.0)
                && toggle_bounds.origin.x + toggle_bounds.size.width
                    <= panel_bounds.origin.x + panel_bounds.size.width + px(1.0),
            "preview toggle must fit inside 390 px panel: {toggle_bounds:?}"
        );

        // Clicking toggle switches cleanly to full-width unclipped preview pane.
        app.click("preview-toggle", cx);
        assert!(app.read(cx, |p, _| p.is_preview_open_narrow()));
        assert!(app.bounds("results", cx).is_none());
        let preview_bounds = app
            .bounds("preview", cx)
            .expect("toggled narrow preview pane must render");
        assert!(preview_bounds.size.width > px(300.0));
        assert!(
            preview_bounds.origin.x >= panel_bounds.origin.x
                && preview_bounds.origin.x + preview_bounds.size.width
                    <= panel_bounds.origin.x + panel_bounds.size.width + px(1.0),
            "narrow preview pane must not clip horizontally: {preview_bounds:?} vs {panel_bounds:?}"
        );
        assert!(
            preview_bounds.origin.y >= panel_bounds.origin.y
                && preview_bounds.origin.y + preview_bounds.size.height
                    <= panel_bounds.origin.y + panel_bounds.size.height + px(1.0),
            "narrow preview pane must not clip vertically: {preview_bounds:?} vs {panel_bounds:?}"
        );

        // Escape collapses narrow preview cleanly back to the results list without clearing query.
        app.press("escape", cx);
        assert!(!app.read(cx, |p, _| p.is_preview_open_narrow()));
        assert!(app.bounds("results", cx).is_some());
        assert!(app.bounds("preview", cx).is_none());
        assert_eq!(app.read(cx, |p, _| p.revision()), rev);

        // Keyboard shortcut Ctrl+P toggles preview back open cleanly.
        app.press("ctrl-p", cx);
        assert!(app.read(cx, |p, _| p.is_preview_open_narrow()));
        assert!(app.bounds("preview", cx).is_some());
    }

    // Pure middle-elision helper sanity check on Unicode paths.
    let elided = middle_path(
        "C:/Users/admin/Documents/Projects/Vane/crates/preview.rs",
        24,
    );
    assert!(elided.chars().count() <= 24);
    assert!(elided.contains('…'));
    let dummy_range = MatchRange {
        chars: 0..1,
        bytes: 0..1,
    };
    assert_eq!(dummy_range.chars.start, 0);
}

#[test]
fn preview_breadcrumb_never_shows_verbatim_prefix() {
    use std::path::Path;

    assert_eq!(
        crumbs(Path::new(r"\\?\C:\Users\admin\Documents")),
        "C: › Users › admin › Documents"
    );
    assert_eq!(
        crumbs(Path::new(r"\\?\UNC\fileserver\share\docs")),
        "fileserver › share › docs"
    );
    assert_eq!(crumbs(Path::new(r"D:\plain\folder")), "D: › plain › folder");
}
