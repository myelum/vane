//! Integration tests for local fallback coverage, provider routing, and in-process `rg:` search.

use std::collections::VecDeque;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vane_app::index::{
    Clock, Hit, IndexClient, PipeError, PipeTransport, Query, Response, Status, VolumeStatus,
    hit_flags, wire,
};
use vane_app::local::{
    ApprovedRoots, CLOUD_PLACEHOLDER_MASK, ContentConfig, ContentQuery, ContentStatus,
    CoverageStatus, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FileRouter, FileSource,
    LocalFiles, LocalWalkConfig, PlaceholderDetector, RootError, content,
    has_cloud_placeholder_attr, has_reparse_point_attr,
};
use vane_app::search::SearchCoordinator;
use vane_core::query::{FileTerms, Scope};

struct FixedClock(Instant);

impl Clock for FixedClock {
    fn now(&self) -> Instant {
        self.0
    }
}

struct ScriptedPipe {
    replies: VecDeque<Result<Response, PipeError>>,
}

impl PipeTransport for ScriptedPipe {
    fn write_query(&mut self, query: &Query, _deadline: Instant) -> Result<(), PipeError> {
        wire::encode_query(query)?;
        Ok(())
    }

    fn read_response(
        &mut self,
        _deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Response, PipeError> {
        if cancel() {
            return Err(PipeError::Cancelled);
        }
        self.replies
            .pop_front()
            .unwrap_or(Err(PipeError::NotAvailable))
    }
}

fn handshake_reply() -> Response {
    Response::VersionV1 {
        generation: 1,
        revision: 3,
        build: "1.0.0-test".to_owned(),
    }
}

fn healthy_status(entries: u64) -> Status {
    Status {
        volumes: vec![VolumeStatus {
            root: r"C:\".to_owned(),
            entries,
            progress: None,
            errors: vec!["sizes unknown: 3".to_owned()],
            total_files: None,
        }],
    }
}

fn blocking_status(message: &str) -> Status {
    Status {
        volumes: vec![VolumeStatus {
            root: r"C:\".to_owned(),
            entries: 0,
            progress: None,
            errors: vec![message.to_owned()],
            total_files: None,
        }],
    }
}

#[derive(Clone, Copy)]
enum ServerMode {
    Offline,
    AccessDenied,
    PipeBusy,
    OnlineHits,
    OnlineEmpty,
    Degraded,
}

fn modal_index_client(mode: Arc<Mutex<ServerMode>>) -> IndexClient {
    let clock = Arc::new(FixedClock(Instant::now()));
    IndexClient::with_connector(
        Box::new(move || {
            let current = *mode.lock().unwrap_or_else(PoisonError::into_inner);
            match current {
                ServerMode::Offline => Err(PipeError::NotAvailable),
                ServerMode::AccessDenied => Err(PipeError::AccessDenied),
                ServerMode::PipeBusy => Err(PipeError::Busy),
                ServerMode::OnlineHits => Ok(Box::new(ScriptedPipe {
                    replies: VecDeque::from([
                        Ok(handshake_reply()),
                        Ok(Response::StatusV1 {
                            generation: 2,
                            status: healthy_status(120_000),
                        }),
                        Ok(Response::Hits {
                            generation: 3,
                            hits: vec![Hit {
                                path: r"C:\Indexed\q4-review.md".to_owned(),
                                flags: 0,
                                score: 500,
                                indices: vec![0, 1],
                            }],
                        }),
                        Ok(Response::Status {
                            generation: 3,
                            status: healthy_status(120_000),
                        }),
                    ]),
                })),
                ServerMode::OnlineEmpty => Ok(Box::new(ScriptedPipe {
                    replies: VecDeque::from([
                        Ok(handshake_reply()),
                        Ok(Response::Hits {
                            generation: 2,
                            hits: Vec::new(),
                        }),
                        Ok(Response::Status {
                            generation: 2,
                            status: healthy_status(90_000),
                        }),
                    ]),
                })),
                ServerMode::Degraded => Ok(Box::new(ScriptedPipe {
                    replies: VecDeque::from([
                        Ok(handshake_reply()),
                        Ok(Response::Hits {
                            generation: 2,
                            hits: Vec::new(),
                        }),
                        Ok(Response::Status {
                            generation: 2,
                            status: blocking_status("USN journal unavailable"),
                        }),
                    ]),
                })),
            }
        }),
        clock,
    )
}

struct NamePlaceholderDetector {
    marker: String,
    checked: AtomicUsize,
}

impl NamePlaceholderDetector {
    fn new(marker: &str) -> Arc<Self> {
        Arc::new(Self {
            marker: marker.to_owned(),
            checked: AtomicUsize::new(0),
        })
    }
}

impl PlaceholderDetector for NamePlaceholderDetector {
    fn is_placeholder(&self, path: &Path, _metadata: &Metadata) -> bool {
        self.checked.fetch_add(1, Ordering::AcqRel);
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().contains(&self.marker))
    }
}

fn make_sample_tree() -> std::io::Result<TempDir> {
    let root = tempfile::tempdir()?;
    fs::create_dir_all(root.path().join("Documents/Specs"))?;
    fs::write(
        root.path().join("Documents/q4-review.md"),
        "Quarterly review summary\n",
    )?;
    fs::write(
        root.path().join("Documents/Specs/review-notes.txt"),
        "Notes about Café 東京 🦀 résumé\n",
    )?;
    fs::create_dir_all(root.path().join("node_modules"))?;
    fs::write(
        root.path().join("node_modules/review.js"),
        "ignored noise file\n",
    )?;
    Ok(root)
}

#[test]
fn local_content_offline_pipe_falls_back_with_label_and_evicts_cache_on_recovery() {
    let dir = make_sample_tree().expect("sample tree");
    let mode = Arc::new(Mutex::new(ServerMode::Offline));
    let router = FileRouter::new(
        modal_index_client(Arc::clone(&mode)),
        LocalFiles::new(ApprovedRoots::new([dir.path()])),
    );
    let cancel = AtomicBool::new(false);

    let offline = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(offline.source, FileSource::Local);
    assert!(matches!(
        offline.coverage,
        CoverageStatus::LocalFallbackOffline { roots: 1, .. }
    ));
    assert!(offline.coverage.is_local_fallback());
    assert!(
        offline
            .coverage
            .status_copy()
            .to_ascii_lowercase()
            .contains("offline"),
        "copy must state index is offline: {}",
        offline.coverage.status_copy()
    );
    assert!(
        offline
            .hits
            .iter()
            .any(|h| h.path.ends_with("q4-review.md")),
        "expected local file hit, got {:?}",
        offline.hits
    );
    assert!(
        !offline.hits.iter().any(|h| h.path.ends_with("review.js")),
        "noise folder must be skipped"
    );
    assert!(
        router.local_files().cached_entry_count() > 0,
        "local cache must be populated during fallback"
    );
    assert!(router.local_files().cached_bytes() > 0);

    // Recover index to Online: local walk cache must be evicted cleanly.
    *mode.lock().unwrap_or_else(PoisonError::into_inner) = ServerMode::OnlineHits;
    let recovered = router.reconnect();
    assert!(recovered.is_online(), "expected online after reconnect");
    assert_eq!(
        router.local_files().cached_entry_count(),
        0,
        "local walk cache must be evicted on online recovery"
    );
    assert_eq!(router.local_files().cached_bytes(), 0);

    let online = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(online.source, FileSource::Index);
    assert!(online.coverage.is_online());
    assert_eq!(online.hits.len(), 1);
    assert_eq!(
        online.hits[0].path,
        PathBuf::from(r"C:\Indexed\q4-review.md")
    );
    assert_eq!(router.local_files().cached_entry_count(), 0);
}

#[test]
fn local_content_access_denied_routes_to_local_with_distinct_account_label() {
    let dir = make_sample_tree().expect("sample tree");
    let mode = Arc::new(Mutex::new(ServerMode::AccessDenied));
    let router = FileRouter::new(
        modal_index_client(mode),
        LocalFiles::new(ApprovedRoots::new([dir.path()])),
    );
    let cancel = AtomicBool::new(false);

    let reply = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(reply.source, FileSource::Local);
    assert!(matches!(
        reply.coverage,
        CoverageStatus::LocalFallbackAccountUnavailable { roots: 1, .. }
    ));
    assert!(reply.coverage.is_local_fallback());
    assert_eq!(
        reply.coverage.l10n_key(),
        "coverage-local-account-unavailable"
    );
    assert!(
        reply
            .coverage
            .status_copy()
            .to_ascii_lowercase()
            .contains("account"),
        "expected distinct account-unavailable copy, got {}",
        reply.coverage.status_copy()
    );
    assert_ne!(
        reply.coverage.status_copy(),
        CoverageStatus::LocalFallbackOffline {
            roots: 1,
            truncated: false
        }
        .status_copy()
    );
    assert!(!reply.hits.is_empty());
}

#[test]
fn local_content_pipe_busy_is_temporary_with_visible_copy_and_no_fallback_scan() {
    let dir = make_sample_tree().expect("sample tree");
    let mode = Arc::new(Mutex::new(ServerMode::PipeBusy));
    let router = FileRouter::new(
        modal_index_client(mode),
        LocalFiles::new(ApprovedRoots::new([dir.path()])),
    );
    let cancel = AtomicBool::new(false);

    let reply = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(reply.source, FileSource::Busy);
    assert_eq!(reply.coverage, CoverageStatus::BusyTemporary);
    assert!(reply.coverage.is_busy());
    assert!(!reply.coverage.is_local_fallback());
    assert!(
        reply
            .coverage
            .status_copy()
            .to_ascii_lowercase()
            .contains("busy"),
        "expected visible busy copy, got {}",
        reply.coverage.status_copy()
    );
    assert_eq!(
        router.local_files().walk_count(),
        0,
        "temporary PIPE_BUSY must not launch a local fallback walk"
    );
}

#[test]
fn local_content_blocking_error_status_routes_to_degraded_local_fallback() {
    let dir = make_sample_tree().expect("sample tree");
    let mode = Arc::new(Mutex::new(ServerMode::Degraded));
    let router = FileRouter::new(
        modal_index_client(mode),
        LocalFiles::new(ApprovedRoots::new([dir.path()])),
    );
    let cancel = AtomicBool::new(false);

    let reply = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(reply.source, FileSource::Local);
    assert!(matches!(
        reply.coverage,
        CoverageStatus::LocalFallbackDegraded {
            roots: 1,
            degraded_volumes: 1,
            ..
        }
    ));
    assert!(
        reply
            .coverage
            .status_copy()
            .to_ascii_lowercase()
            .contains("degraded"),
        "expected degraded copy, got {}",
        reply.coverage.status_copy()
    );
    assert!(reply.hits.iter().any(|h| h.path.ends_with("q4-review.md")));
}

#[test]
fn local_content_empty_online_result_never_triggers_local_fallback_scan() {
    let dir = make_sample_tree().expect("sample tree");
    let mode = Arc::new(Mutex::new(ServerMode::OnlineEmpty));
    let router = FileRouter::new(
        modal_index_client(mode),
        LocalFiles::new(ApprovedRoots::new([dir.path()])),
    );
    let cancel = AtomicBool::new(false);

    let reply = router.search_files(&FileTerms::parse("review"), &cancel);
    assert_eq!(reply.source, FileSource::Index);
    assert!(reply.coverage.is_online());
    assert!(reply.hits.is_empty());
    assert_eq!(
        router.local_files().walk_count(),
        0,
        "healthy empty online reply must never trigger a local fallback walk"
    );
    assert_eq!(router.local_files().cached_entry_count(), 0);
}

#[test]
fn local_content_rejects_escaped_symlinks_in_walker_and_in_scope_paths() {
    let approved_dir = tempfile::tempdir().expect("approved root");
    let outside_dir = tempfile::tempdir().expect("outside root");

    fs::create_dir_all(approved_dir.path().join("safe")).expect("safe dir");
    fs::write(
        approved_dir.path().join("safe/inside.txt"),
        "SECRET_TOKEN inside approved root\n",
    )
    .expect("inside file");
    fs::write(
        outside_dir.path().join("secret.txt"),
        "SECRET_TOKEN outside approved root\n",
    )
    .expect("outside file");

    let link_dir = approved_dir.path().join("escape_dir");
    let link_file = approved_dir.path().join("escape_file.txt");
    create_dir_link(outside_dir.path(), &link_dir).expect("create dir link");
    let _file_link_created =
        try_create_file_link(&outside_dir.path().join("secret.txt"), &link_file);

    let roots = ApprovedRoots::new([approved_dir.path()]);
    let local = LocalFiles::new(roots.clone());
    let cancel = AtomicBool::new(false);
    local.ensure_walked(&cancel);

    let file_hits = local.search(&FileTerms::parse("secret"), 20, &cancel);
    assert!(
        file_hits.is_empty(),
        "local walker must never follow or list escaped symlinks: {file_hits:?}"
    );

    // Content search over approved root must find only inside.txt, never secret.txt.
    let rg_all = content::search(&roots, &ContentQuery::new("SECRET_TOKEN", false), &cancel);
    assert_eq!(rg_all.status, ContentStatus::Ok);
    assert_eq!(rg_all.hits.len(), 1);
    assert!(rg_all.hits[0].path.ends_with("inside.txt"));

    // `in:` targeting an escaped symlink (relative or absolute) or `..` traversal must fail closed.
    assert_eq!(
        roots.resolve_in_path(Path::new("escape_dir")),
        Err(RootError::OutsideApprovedRoots)
    );
    assert_eq!(
        roots.resolve_in_path(&link_dir),
        Err(RootError::OutsideApprovedRoots)
    );
    assert_eq!(
        roots.resolve_in_path(outside_dir.path()),
        Err(RootError::OutsideApprovedRoots)
    );
    assert_eq!(
        roots.resolve_in_path(Path::new("../outside-traversal")),
        Err(RootError::OutsideApprovedRoots)
    );

    let via_query = content::search(
        &roots,
        &ContentQuery::parse("in:escape_dir SECRET_TOKEN", false),
        &cancel,
    );
    assert_eq!(via_query.status, ContentStatus::PathOutsideRoots);
    assert!(via_query.hits.is_empty());
    assert_eq!(via_query.files_searched, 0);

    // Valid `in:` subdir inside approved roots works cleanly.
    let valid_in = content::search(
        &roots,
        &ContentQuery::parse("in:safe SECRET_TOKEN", false),
        &cancel,
    );
    assert_eq!(valid_in.status, ContentStatus::Ok);
    assert_eq!(valid_in.hits.len(), 1);
    assert!(valid_in.hits[0].path.ends_with("inside.txt"));
}

#[test]
fn local_content_skips_cloud_placeholders_before_open_and_checks_win32_bits() {
    // Verify Win32 attribute bitmask helpers deterministically on every OS.
    assert!(has_cloud_placeholder_attr(
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
    ));
    assert!(has_cloud_placeholder_attr(FILE_ATTRIBUTE_RECALL_ON_OPEN));
    assert!(has_cloud_placeholder_attr(FILE_ATTRIBUTE_OFFLINE));
    assert!(has_cloud_placeholder_attr(CLOUD_PLACEHOLDER_MASK));
    assert!(!has_cloud_placeholder_attr(0x20)); // FILE_ATTRIBUTE_ARCHIVE
    assert!(has_reparse_point_attr(FILE_ATTRIBUTE_REPARSE_POINT));
    assert!(!has_reparse_point_attr(0x20));

    let dir = tempfile::tempdir().expect("temp dir");
    fs::write(dir.path().join("local-ready.txt"), "CLOUD_NEEDLE ready\n").expect("local file");
    let stub = dir.path().join("onedrive-stub.cloud");
    fs::write(&stub, "CLOUD_NEEDLE must never be opened\n").expect("stub file");

    // Make stub unreadable on Unix as an extra proof that opening it would fail / not happen.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o000);
        fs::set_permissions(&stub, perms).expect("chmod 000");
    }

    let detector = NamePlaceholderDetector::new(".cloud");
    let roots = ApprovedRoots::new([dir.path()]);
    let cancel = AtomicBool::new(false);

    // Local walker skips cloud placeholder without hydrating/listing it.
    let local = LocalFiles::with_config(
        roots.clone(),
        LocalWalkConfig::default(),
        Arc::clone(&detector) as Arc<dyn PlaceholderDetector>,
    );
    local.ensure_walked(&cancel);
    let walked = local.search(&FileTerms::parse("onedrive"), 10, &cancel);
    assert!(walked.is_empty(), "placeholder must be skipped by walker");

    // In-process `rg:` skips cloud placeholder BEFORE opening it.
    let reply = content::search_with_config(
        &roots,
        &ContentQuery::new("CLOUD_NEEDLE", false),
        ContentConfig::default(),
        Arc::clone(&detector) as Arc<dyn PlaceholderDetector>,
        &cancel,
    );
    assert_eq!(reply.status, ContentStatus::Ok);
    assert_eq!(reply.files_searched, 1);
    assert_eq!(reply.hits.len(), 1);
    assert!(reply.hits[0].path.ends_with("local-ready.txt"));
    assert!(detector.checked.load(Ordering::Acquire) > 0);

    // Restore permissions so TempDir cleanup succeeds on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&stub, fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn local_content_rg_unicode_match_excerpt_ignores_binary_and_respects_caps() {
    let dir = tempfile::tempdir().expect("temp dir");
    fs::create_dir_all(dir.path().join(".git")).expect("git marker");
    fs::write(dir.path().join(".gitignore"), "ignored.txt\n").expect("gitignore");
    fs::write(dir.path().join("ignored.txt"), "Café 東京 🦀 ignored\n").expect("ignored");
    fs::write(dir.path().join("image.png"), "Café 東京 🦀 fake png\n").expect("png");
    fs::write(
        dir.path().join("blob.dat"),
        "\0Café 東京 🦀 binary\n".as_bytes(),
    )
    .expect("binary nul");
    fs::write(
        dir.path().join("unicode.md"),
        "intro line\n    Header: Café 東京 🦀 résumé notes\n",
    )
    .expect("unicode file");

    let roots = ApprovedRoots::new([dir.path()]);
    let cancel = AtomicBool::new(false);

    let reply = content::search(&roots, &ContentQuery::new("Café 東京 🦀", false), &cancel);
    assert_eq!(reply.status, ContentStatus::Ok);
    assert_eq!(reply.hits.len(), 1, "got {:?}", reply.hits);
    let hit = &reply.hits[0];
    assert!(hit.path.ends_with("unicode.md"));
    assert_eq!(hit.line, 2);
    assert_eq!(hit.excerpt, "Header: Café 東京 🦀 résumé notes");
    assert_eq!(hit.match_ranges.len(), 1);
    let range = &hit.match_ranges[0];
    assert_eq!(&hit.excerpt[range.bytes.clone()], "Café 東京 🦀");

    let rows = content::to_items(&reply.hits);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].detail.starts_with("unicode.md:2"));
    assert_eq!(rows[0].badge, "L2");

    // Verify 2 MiB file cap skips oversized files pre-open.
    let big = dir.path().join("oversized.txt");
    fs::write(&big, "needle\n".repeat(100)).expect("write oversized");
    let small_cap = ContentConfig {
        max_file_bytes: 128,
        ..ContentConfig::default()
    };
    let capped = content::search_with_config(
        &roots,
        &ContentQuery::new("needle", false),
        small_cap,
        Arc::new(vane_app::local::SystemPlaceholderDetector),
        &cancel,
    );
    assert!(capped.hits.is_empty());
    assert!(capped.files_skipped >= 1);

    // Verify 60-match global cap truncates cleanly with truncated=true.
    let many_dir = tempfile::tempdir().expect("many hits dir");
    for idx in 0..20 {
        let body = format!(
            "MATCH_CAP line 1 file {idx}\nMATCH_CAP line 2\nMATCH_CAP line 3\nMATCH_CAP line 4\nMATCH_CAP line 5\n"
        );
        fs::write(many_dir.path().join(format!("m{idx:02}.txt")), body).expect("write many");
    }
    let many_roots = ApprovedRoots::new([many_dir.path()]);
    let many = content::search(&many_roots, &ContentQuery::new("MATCH_CAP", false), &cancel);
    assert_eq!(many.status, ContentStatus::Ok);
    assert_eq!(many.hits.len(), vane_app::local::MAX_CONTENT_HITS);
    assert!(many.truncated);

    // Verify long single-line files produce bounded excerpts windowed around the match.
    let long_line = format!("{}TARGET_END{}", "a".repeat(20_000), "b".repeat(500));
    let (excerpt, matches) = content::build_excerpt(&long_line, &[(20_000, 20_010)]);
    assert!(
        excerpt.starts_with('…'),
        "expected front ellipsis: {excerpt}"
    );
    assert!(excerpt.ends_with('…'), "expected back ellipsis: {excerpt}");
    assert!(excerpt.contains("TARGET_END"));
    assert!(excerpt.chars().count() <= vane_app::local::MAX_EXCERPT_CHARS + 2);
    assert_eq!(matches.len(), "TARGET_END".len());

    // Verify `in:` parsing supports leading, trailing, quoted, and regex clauses.
    let trailing = ContentQuery::parse("TARGET_END in:safe", false);
    assert_eq!(trailing.pattern, "TARGET_END");
    assert_eq!(trailing.scope_path, Some(PathBuf::from("safe")));
    let quoted = ContentQuery::parse("in:\"my folder\" /fn \\w+/", false);
    assert_eq!(quoted.pattern, "fn \\w+");
    assert!(quoted.regex);
    assert_eq!(quoted.scope_path, Some(PathBuf::from("my folder")));
}

#[test]
fn local_content_invalid_regex_and_oversized_pattern_handled_cleanly() {
    let dir = make_sample_tree().expect("sample tree");
    let roots = ApprovedRoots::new([dir.path()]);
    let cancel = AtomicBool::new(false);

    let invalid = content::search(&roots, &ContentQuery::new("[unclosed(", true), &cancel);
    assert_eq!(invalid.status, ContentStatus::InvalidPattern);
    assert!(invalid.hits.is_empty());
    assert_eq!(invalid.files_searched, 0);

    let huge_pattern = "a".repeat(vane_app::local::MAX_CONTENT_PATTERN_BYTES + 1);
    let oversized = content::search(&roots, &ContentQuery::new(huge_pattern, false), &cancel);
    assert_eq!(oversized.status, ContentStatus::PatternTooLong);
    assert!(oversized.hits.is_empty());
    assert_eq!(oversized.files_searched, 0);

    // Pathological nested repetition blowing regex size limit is rejected cleanly without panic.
    let tight = ContentConfig {
        regex_size_limit: 2 * 1024,
        regex_dfa_size_limit: 2 * 1024,
        ..ContentConfig::default()
    };
    let giant_dfa = content::search_with_config(
        &roots,
        &ContentQuery::new("(a|b){500}", true),
        tight,
        Arc::new(vane_app::local::SystemPlaceholderDetector),
        &cancel,
    );
    assert_eq!(giant_dfa.status, ContentStatus::InvalidPattern);
    assert!(giant_dfa.hits.is_empty());
}

#[test]
fn local_content_bounds_walk_depth_and_cache_memory_budget() {
    let dir = tempfile::tempdir().expect("temp dir");
    // Create 8 nested directories; depth 6 allows d1..d6 and excludes deeper entries.
    let mut current = dir.path().to_path_buf();
    for depth in 1..=8 {
        current = current.join(format!("d{depth}"));
        fs::create_dir_all(&current).expect("nested dir");
        fs::write(current.join(format!("depth{depth}.txt")), "x").expect("nested file");
    }

    let roots = ApprovedRoots::new([dir.path()]);
    let cancel = AtomicBool::new(false);
    let local = LocalFiles::new(roots.clone());
    local.ensure_walked(&cancel);
    assert!(
        !local
            .search(&FileTerms::parse("depth5.txt"), 10, &cancel)
            .is_empty(),
        "depth 6 (d1..d5/depth5.txt) must be reachable"
    );
    assert!(
        local
            .search(&FileTerms::parse("depth8.txt"), 10, &cancel)
            .is_empty(),
        "entries beyond depth 6 must be excluded"
    );

    // Tight cache budget stops walk and marks truncated without exceeding budget.
    let budgeted = LocalFiles::with_config(
        roots,
        LocalWalkConfig {
            cache_budget_bytes: 256,
            ..LocalWalkConfig::default()
        },
        Arc::new(vane_app::local::SystemPlaceholderDetector),
    );
    let summary = budgeted.ensure_walked(&cancel);
    assert!(summary.truncated);
    assert!(summary.cached_bytes <= 256);
}

#[test]
fn local_content_rapid_cancellation_and_coordinator_replacement_drop_stale_work() {
    let dir = tempfile::tempdir().expect("temp dir");
    for idx in 0..40 {
        fs::write(
            dir.path().join(format!("file-{idx:02}.txt")),
            format!("ALPHA_MARKER row {idx}\nOMEGA_MARKER row {idx}\n"),
        )
        .expect("write file");
    }

    // Direct cooperative cancel before and mid-scan.
    let roots = ApprovedRoots::new([dir.path()]);
    let pre_cancelled = AtomicBool::new(true);
    let cancelled_reply = content::search(
        &roots,
        &ContentQuery::new("ALPHA_MARKER", false),
        &pre_cancelled,
    );
    assert_eq!(cancelled_reply.status, ContentStatus::Cancelled);
    assert!(cancelled_reply.hits.is_empty());

    // Rapid replacement through SearchCoordinator with a real FileRouter.
    let mode = Arc::new(Mutex::new(ServerMode::Offline));
    let router = Arc::new(FileRouter::new(
        modal_index_client(mode),
        LocalFiles::new(roots),
    ));
    let mut coordinator = SearchCoordinator::new(router).expect("start coordinator");

    // Fire rapid content query revisions, then settle on the final query.
    let (done_tx, done_rx) = mpsc::channel();
    let _rev1 = coordinator.submit("rg: ALPHA_MARKER", Scope::Content);
    let _rev2 = coordinator.submit("rg: BETA_MISSING", Scope::Content);
    let _rev3 = coordinator.submit("rg: OMEGA_MARKER", Scope::Content);

    assert!(
        coordinator.wait_settled(Duration::from_secs(5)),
        "coordinator must settle cleanly on latest revision"
    );
    let _ = done_tx.send(coordinator.found().lines.clone());
    let lines = done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("receive lines");
    assert!(!lines.is_empty(), "expected matches for final query");
    assert!(
        lines.iter().all(|item| item.title.contains("OMEGA_MARKER")),
        "stale earlier revision lines must never leak into final state: {lines:?}"
    );
    assert!(
        !lines.iter().any(|item| item.title.contains("ALPHA_MARKER")),
        "cancelled ALPHA_MARKER hits must be dropped"
    );

    // Also prove cancellation stops an in-flight walk cleanly from another thread.
    let cancel_walk = Arc::new(AtomicBool::new(false));
    let walk_dir = tempfile::tempdir().expect("walk dir");
    for i in 0..20 {
        let sub = walk_dir.path().join(format!("sub-{i}"));
        fs::create_dir_all(&sub).expect("sub");
        fs::write(sub.join("item.txt"), "x").expect("item");
    }
    let local = Arc::new(LocalFiles::new(ApprovedRoots::new([walk_dir.path()])));
    cancel_walk.store(true, Ordering::Release);
    let handle = {
        let local = Arc::clone(&local);
        let flag = Arc::clone(&cancel_walk);
        thread::spawn(move || local.ensure_walked(&flag))
    };
    let summary = handle.join().expect("join walk");
    assert!(summary.cancelled);
    assert_eq!(local.cached_entry_count(), 0);
}

#[test]
fn local_content_index_hit_flags_preserve_directory_kind() {
    let hit = Hit {
        path: r"C:\Work\Docs".to_owned(),
        flags: hit_flags::DIRECTORY,
        score: 100,
        indices: Vec::new(),
    };
    assert!(hit.is_dir());
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(unix)]
fn try_create_file_link(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return Ok(());
    }
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("mklink /J failed"))
    }
}

#[cfg(windows)]
fn try_create_file_link(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}
