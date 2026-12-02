//! Golden wire fixture, framing safety, client cap, and state-machine tests for the index client.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use vane_app::index::{
    Clock, FrameError, Hit, IDLE_RELEASE_AFTER, IndexAnswer, IndexClient, LinkStatus,
    MAX_EXT_COUNT, MAX_EXT_JOINED_BYTES, MAX_FRAME_BYTES, MAX_HITS, MAX_QUERY_TERMS,
    MAX_TERM_BYTES, OFFLINE_RETRY_AFTER, PipeError, PipeTransport, Query, QueryTerm, Request,
    Response, Status, VolumeStatus, hit_flags, wire,
};

const GOLDEN_VERSION_V1_REQ: &[u8] = include_bytes!("fixtures/index_wire/version_v1_request.bin");
const GOLDEN_VERSION_V1_REPLY: &[u8] = include_bytes!("fixtures/index_wire/version_v1_reply.bin");
const GOLDEN_QUERY_TERMS_REQ: &[u8] = include_bytes!("fixtures/index_wire/query_terms_request.bin");
const GOLDEN_HITS_REPLY: &[u8] = include_bytes!("fixtures/index_wire/hits_reply.bin");
const GOLDEN_STATUS_HEALTHY: &[u8] = include_bytes!("fixtures/index_wire/status_healthy_reply.bin");
const GOLDEN_STATUS_BLOCKING: &[u8] =
    include_bytes!("fixtures/index_wire/status_blocking_error_reply.bin");
const GOLDEN_STATUS_V1_REQ: &[u8] = include_bytes!("fixtures/index_wire/status_v1_request.bin");
const GOLDEN_STATUS_V1_REPLY: &[u8] = include_bytes!("fixtures/index_wire/status_v1_reply.bin");

struct FakeClock {
    now: Mutex<Instant>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Instant::now()),
        })
    }

    fn advance(&self, delta: Duration) {
        let mut guard = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *guard += delta;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn frame_raw(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[derive(Default)]
struct PipeLog {
    connects: AtomicUsize,
    drops: AtomicUsize,
    queries: Mutex<Vec<Query>>,
}

struct ScriptedPipe {
    log: Arc<PipeLog>,
    replies: VecDeque<Result<Response, PipeError>>,
    cancel_on_read: Arc<AtomicBool>,
}

impl Drop for ScriptedPipe {
    fn drop(&mut self) {
        self.log.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl PipeTransport for ScriptedPipe {
    fn write_query(&mut self, query: &Query, _deadline: Instant) -> Result<(), PipeError> {
        wire::encode_query(query)?;
        self.log
            .queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.clone());
        Ok(())
    }

    fn read_response(
        &mut self,
        _deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Response, PipeError> {
        if cancel() || self.cancel_on_read.swap(false, Ordering::SeqCst) {
            return Err(PipeError::Cancelled);
        }
        self.replies
            .pop_front()
            .unwrap_or(Err(PipeError::NotAvailable))
    }
}

fn healthy_status(entries: u64) -> Status {
    Status {
        volumes: vec![VolumeStatus {
            root: r"C:\".to_owned(),
            entries,
            progress: None,
            errors: vec!["sizes unknown: 7".to_owned()],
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

fn sample_hit(path: &str, flags: u16) -> Hit {
    Hit {
        path: path.to_owned(),
        flags,
        score: 100,
        indices: vec![0, 1],
    }
}

fn search_request(name: &str) -> Request {
    Request {
        terms: vec![QueryTerm::Name(name.to_owned())],
    }
}

#[test]
fn index_wire_golden_version_v1_request_and_reply() {
    let encoded = wire::encode_query(&Query {
        request: Request::version_v1(),
        generation: 1,
    })
    .expect("encode VersionV1 query");
    assert_eq!(encoded, GOLDEN_VERSION_V1_REQ);

    let decoded = wire::decode_response(GOLDEN_VERSION_V1_REPLY).expect("decode VersionV1 reply");
    assert_eq!(
        decoded,
        Response::VersionV1 {
            generation: 1,
            revision: 3,
            build: "1.0.0".to_owned(),
        }
    );
}

#[test]
fn index_wire_golden_query_terms_and_hits_directory_flag() {
    let encoded = wire::encode_query(&Query {
        request: Request {
            terms: vec![
                QueryTerm::Name("report".to_owned()),
                QueryTerm::Path("src/".to_owned()),
                QueryTerm::Ext(vec!["md".to_owned(), "rs".to_owned()]),
            ],
        },
        generation: 2,
    })
    .expect("encode multi-term search query");
    assert_eq!(encoded, GOLDEN_QUERY_TERMS_REQ);

    let Response::Hits { generation, hits } =
        wire::decode_response(GOLDEN_HITS_REPLY).expect("decode Hits reply")
    else {
        panic!("expected Response::Hits");
    };
    assert_eq!(generation, 2);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].path, r"C:\Work\src\report");
    assert_eq!(hits[0].flags, hit_flags::DIRECTORY);
    assert!(hits[0].is_dir(), "directory bit must decode from golden");
    assert_eq!(hits[0].score, 950);
    assert_eq!(hits[0].indices, vec![0, 1, 2, 3, 4, 5]);

    assert_eq!(hits[1].path, r"C:\Work\src\report.md");
    assert_eq!(hits[1].flags, hit_flags::HIDDEN);
    assert!(!hits[1].is_dir());
    assert_eq!(hits[1].score, 820);
    assert_eq!(hits[1].indices, vec![12, 13, 14]);
}

#[test]
fn index_wire_golden_status_healthy_blocking_and_status_v1() {
    let Response::Status { generation, status } =
        wire::decode_response(GOLDEN_STATUS_HEALTHY).expect("decode healthy Status")
    else {
        panic!("expected Response::Status");
    };
    assert_eq!(generation, 2);
    assert!(!status.has_blocking_error());
    assert_eq!(status.total_entries(), 2_970_000);

    let Response::Status { status, .. } =
        wire::decode_response(GOLDEN_STATUS_BLOCKING).expect("decode blocking Status")
    else {
        panic!("expected Response::Status");
    };
    assert!(status.has_blocking_error());

    let encoded_v1 = wire::encode_query(&Query {
        request: Request::status_v1(),
        generation: 3,
    })
    .expect("encode StatusV1 request");
    assert_eq!(encoded_v1, GOLDEN_STATUS_V1_REQ);

    let Response::StatusV1 { generation, status } =
        wire::decode_response(GOLDEN_STATUS_V1_REPLY).expect("decode StatusV1 reply")
    else {
        panic!("expected Response::StatusV1");
    };
    assert_eq!(generation, 3);
    assert_eq!(status.volumes.len(), 1);
    assert_eq!(status.volumes[0].entries, 1_200_000);
    assert_eq!(status.volumes[0].progress, Some(64));
    assert_eq!(status.volumes[0].total_files, Some(1_875_000));
}

#[test]
fn index_wire_rejects_oversized_truncated_and_trailing_frames() {
    let over = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes();
    assert!(matches!(
        wire::payload_length(&over),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        wire::payload_length(&u32::MAX.to_le_bytes()),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        wire::decode_response(&over),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        wire::payload_length(&[1, 2, 3]),
        Err(FrameError::Truncated)
    ));

    let truncated = &GOLDEN_VERSION_V1_REPLY[..GOLDEN_VERSION_V1_REPLY.len() - 1];
    assert!(matches!(
        wire::decode_response(truncated),
        Err(FrameError::Truncated)
    ));

    let mut extra_after = GOLDEN_VERSION_V1_REPLY.to_vec();
    extra_after.push(0xAA);
    assert!(matches!(
        wire::decode_response(&extra_after),
        Err(FrameError::TrailingBytes)
    ));

    let mut inner_trailing = GOLDEN_VERSION_V1_REPLY[4..].to_vec();
    inner_trailing.push(0xFF);
    assert!(matches!(
        wire::decode_response(&frame_raw(&inner_trailing)),
        Err(FrameError::TrailingBytes)
    ));
}

#[test]
fn index_wire_bounds_hits_nested_counts_strings_and_reserved_variants() {
    // Response::Hits (discriminant 0) claiming MAX_HITS + 1 hits.
    let mut too_many_hits = Vec::new();
    push_varint(&mut too_many_hits, 0);
    push_varint(&mut too_many_hits, 2);
    push_varint(&mut too_many_hits, (MAX_HITS + 1) as u64);
    assert!(wire::decode_response(&frame_raw(&too_many_hits)).is_err());

    // Response::VersionV1 (discriminant 5) with 257-byte build string (> MAX_BUILD_BYTES).
    let mut long_build = Vec::new();
    push_varint(&mut long_build, 5);
    push_varint(&mut long_build, 1);
    push_varint(&mut long_build, 3);
    push_varint(&mut long_build, 257);
    long_build.resize(long_build.len() + 257, b'x');
    assert!(wire::decode_response(&frame_raw(&long_build)).is_err());

    // Response::Status (discriminant 1) claiming 65 volumes (> MAX_VOLUMES).
    let mut too_many_vols = Vec::new();
    push_varint(&mut too_many_vols, 1);
    push_varint(&mut too_many_vols, 2);
    push_varint(&mut too_many_vols, 65);
    assert!(wire::decode_response(&frame_raw(&too_many_vols)).is_err());

    // Reserved or unknown discriminants (2, 3, 6, 7, 99) must be rejected cleanly.
    for variant in [2u64, 3, 6, 7, 99] {
        let mut payload = Vec::new();
        push_varint(&mut payload, variant);
        push_varint(&mut payload, 1);
        assert!(
            wire::decode_response(&frame_raw(&payload)).is_err(),
            "variant {variant} must be rejected"
        );
    }
}

#[test]
fn index_wire_enforces_client_side_query_caps_before_sending() {
    let at_term_cap = Request {
        terms: vec![QueryTerm::Name("a".to_owned()); MAX_QUERY_TERMS],
    };
    assert!(at_term_cap.is_within_limits());

    let over_term_cap = Request {
        terms: vec![QueryTerm::Name("a".to_owned()); MAX_QUERY_TERMS + 1],
    };
    assert!(matches!(
        wire::encode_query(&Query {
            request: over_term_cap.clone(),
            generation: 2,
        }),
        Err(FrameError::RequestExceedsLimits)
    ));

    let at_name_cap = Request {
        terms: vec![QueryTerm::Name("a".repeat(MAX_TERM_BYTES))],
    };
    assert!(at_name_cap.is_within_limits());

    let over_path_cap = Request {
        terms: vec![QueryTerm::Path("p".repeat(MAX_TERM_BYTES + 1))],
    };
    assert!(!over_path_cap.is_within_limits());

    // Exact Ext joined-bytes cap: 512 + 511 + 1 separator == 1024.
    let at_ext_cap = Request {
        terms: vec![QueryTerm::Ext(vec![
            "a".repeat(512),
            "b".repeat(MAX_EXT_JOINED_BYTES - 513),
        ])],
    };
    assert!(at_ext_cap.is_within_limits());

    let over_ext_bytes = Request {
        terms: vec![QueryTerm::Ext(vec!["a".repeat(512), "b".repeat(512)])],
    };
    assert!(!over_ext_bytes.is_within_limits());

    let over_ext_count = Request {
        terms: vec![QueryTerm::Ext(vec![String::new(); MAX_EXT_COUNT + 1])],
    };
    assert!(!over_ext_count.is_within_limits());

    let mixed_control = Request {
        terms: vec![QueryTerm::VersionV1, QueryTerm::Name("x".to_owned())],
    };
    assert!(!mixed_control.is_within_limits());

    // Over-limit search must never open a pipe or send bytes.
    let connects = Arc::new(AtomicUsize::new(0));
    let connects_c = Arc::clone(&connects);
    let client = IndexClient::with_connector(
        Box::new(move || {
            connects_c.fetch_add(1, Ordering::SeqCst);
            Err(PipeError::NotAvailable)
        }),
        FakeClock::new(),
    );
    assert_eq!(
        client.search(&over_term_cap, &|| false),
        IndexAnswer::RequestExceedsLimits
    );
    assert_eq!(
        client.search(&Request::version_v1(), &|| false),
        IndexAnswer::RequestExceedsLimits
    );
    assert_eq!(connects.load(Ordering::SeqCst), 0);

    // Safe UTF-8 capping helper never splits multi-byte characters and always fits limits.
    let multi = "é".repeat(600); // 1200 UTF-8 bytes
    let built = Request::from_search_terms(&vec![multi; 80], &vec!["rs".to_owned(); 600]);
    assert!(built.is_within_limits());
}

fn scripted_client(log: &Arc<PipeLog>, replies: Vec<Result<Response, PipeError>>) -> IndexClient {
    let log_c = Arc::clone(log);
    let replies = Mutex::new(Some(VecDeque::from(replies)));
    IndexClient::with_connector(
        Box::new(move || {
            log_c.connects.fetch_add(1, Ordering::SeqCst);
            let queue = replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .unwrap_or_default();
            Ok(Box::new(ScriptedPipe {
                log: Arc::clone(&log_c),
                replies: queue,
                cancel_on_read: Arc::new(AtomicBool::new(false)),
            }))
        }),
        FakeClock::new(),
    )
}

#[test]
fn index_wire_handshake_known_revision_and_increasing_generations() {
    let log = Arc::new(PipeLog::default());
    let client = scripted_client(
        &log,
        vec![
            Ok(Response::VersionV1 {
                generation: 1,
                revision: 3,
                build: "1.0.0".to_owned(),
            }),
            Ok(Response::Hits {
                generation: 2,
                hits: vec![sample_hit(r"C:\a", hit_flags::DIRECTORY)],
            }),
            Ok(Response::Status {
                generation: 2,
                status: healthy_status(100),
            }),
            Ok(Response::Hits {
                generation: 3,
                hits: vec![],
            }),
            Ok(Response::Status {
                generation: 3,
                status: healthy_status(100),
            }),
        ],
    );

    assert!(matches!(
        client.search(&search_request("a"), &|| false),
        IndexAnswer::Hits {
            unknown_revision: false,
            ..
        }
    ));
    assert!(matches!(
        client.search(&search_request("b"), &|| false),
        IndexAnswer::Hits {
            ref hits,
            unknown_revision: false,
            ..
        } if hits.is_empty()
    ));
    assert!(!client.status().is_unknown_revision());

    let queries = log.queries.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(queries.len(), 3);
    assert_eq!(queries[0].request, Request::version_v1());
    assert_eq!(
        queries.iter().map(|q| q.generation).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn index_wire_handshake_accepts_newer_revision_and_flags_unknown() {
    let log = Arc::new(PipeLog::default());
    let client = scripted_client(
        &log,
        vec![
            Ok(Response::VersionV1 {
                generation: 1,
                revision: 4,
                build: "1.1.0".to_owned(),
            }),
            Ok(Response::Hits {
                generation: 2,
                hits: vec![sample_hit(r"C:\future", 0)],
            }),
            Ok(Response::Status {
                generation: 2,
                status: healthy_status(42),
            }),
        ],
    );

    let answer = client.search(&search_request("f"), &|| false);
    assert!(matches!(
        answer,
        IndexAnswer::Hits {
            unknown_revision: true,
            ..
        }
    ));
    assert!(client.status().is_unknown_revision());
}

#[test]
fn index_wire_handshake_rejects_older_revision_and_legacy_close() {
    let log_old = Arc::new(PipeLog::default());
    let old_client = scripted_client(
        &log_old,
        vec![Ok(Response::VersionV1 {
            generation: 1,
            revision: 2,
            build: "0.8.0".to_owned(),
        })],
    );
    assert_eq!(
        old_client.search(&search_request("x"), &|| false),
        IndexAnswer::Offline
    );
    assert!(!old_client.is_connected());
    assert_eq!(log_old.drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        old_client.status(),
        LinkStatus::UnsupportedVersion { revision: Some(2) }
    );

    let log_legacy = Arc::new(PipeLog::default());
    let legacy_client = scripted_client(&log_legacy, vec![Err(PipeError::NotAvailable)]);
    assert_eq!(
        legacy_client.on_summon(),
        LinkStatus::UnsupportedVersion { revision: None }
    );
    assert!(!legacy_client.is_connected());
}

#[test]
fn index_wire_summon_hide_and_idle_release_lifecycle() {
    let clock = FakeClock::new();
    let log = Arc::new(PipeLog::default());
    let log_c = Arc::clone(&log);
    let client = IndexClient::with_connector(
        Box::new(move || {
            log_c.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ScriptedPipe {
                log: Arc::clone(&log_c),
                replies: VecDeque::from([Ok(Response::VersionV1 {
                    generation: 1,
                    revision: 3,
                    build: "1.0.0".to_owned(),
                })]),
                cancel_on_read: Arc::new(AtomicBool::new(false)),
            }))
        }),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );

    assert!(matches!(client.on_summon(), LinkStatus::Online { .. }));
    assert!(client.is_connected());
    assert_eq!(log.connects.load(Ordering::SeqCst), 1);

    // Hide immediately releases the shared pipe slot.
    client.on_hide();
    assert!(!client.is_connected());
    assert_eq!(client.status(), LinkStatus::Disconnected);
    assert_eq!(log.drops.load(Ordering::SeqCst), 1);

    // Next summon reconnects immediately (no offline cooldown).
    assert!(matches!(client.on_summon(), LinkStatus::Online { .. }));
    assert_eq!(log.connects.load(Ordering::SeqCst), 2);

    // Idle before timeout keeps handle; after IDLE_RELEASE_AFTER releases handle.
    clock.advance(IDLE_RELEASE_AFTER - Duration::from_secs(1));
    assert!(!client.release_if_idle());
    assert!(client.is_connected());

    clock.advance(Duration::from_secs(1));
    assert!(client.release_if_idle());
    assert!(!client.is_connected());
    assert_eq!(log.drops.load(Ordering::SeqCst), 2);
}

fn modal_client(mode: &Arc<Mutex<u8>>, log: &Arc<PipeLog>, clock: &Arc<FakeClock>) -> IndexClient {
    let log_c = Arc::clone(log);
    let mode_c = Arc::clone(mode);
    IndexClient::with_connector(
        Box::new(move || {
            log_c.connects.fetch_add(1, Ordering::SeqCst);
            let replies = match *mode_c.lock().unwrap_or_else(PoisonError::into_inner) {
                0 => return Err(PipeError::Busy),
                2 => return Err(PipeError::AccessDenied),
                3 => return Err(PipeError::NotAvailable),
                4 => VecDeque::from([
                    Ok(Response::VersionV1 {
                        generation: 1,
                        revision: 3,
                        build: "1.0.0".to_owned(),
                    }),
                    Ok(Response::StatusV1 {
                        generation: 2,
                        status: healthy_status(10),
                    }),
                ]),
                _ => VecDeque::from([
                    Ok(Response::VersionV1 {
                        generation: 1,
                        revision: 3,
                        build: "1.0.0".to_owned(),
                    }),
                    Ok(Response::Hits {
                        generation: 2,
                        hits: vec![],
                    }),
                    Ok(Response::Status {
                        generation: 2,
                        status: healthy_status(10),
                    }),
                ]),
            };
            Ok(Box::new(ScriptedPipe {
                log: Arc::clone(&log_c),
                replies,
                cancel_on_read: Arc::new(AtomicBool::new(false)),
            }))
        }),
        Arc::clone(clock) as Arc<dyn Clock>,
    )
}

#[test]
fn index_wire_pipe_busy_is_temporary_not_offline() {
    let clock = FakeClock::new();
    let mode = Arc::new(Mutex::new(0u8));
    let log = Arc::new(PipeLog::default());
    let client = modal_client(&mode, &log, &clock);

    assert_eq!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::Busy
    );
    assert_eq!(client.status(), LinkStatus::Busy);
    assert_eq!(log.connects.load(Ordering::SeqCst), 1);

    *mode.lock().unwrap_or_else(PoisonError::into_inner) = 1;
    assert!(matches!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::Hits { .. }
    ));
    assert_eq!(log.connects.load(Ordering::SeqCst), 2);
}

#[test]
fn index_wire_offline_cooldown_and_access_denied_state() {
    let clock = FakeClock::new();
    let mode = Arc::new(Mutex::new(3u8));
    let log = Arc::new(PipeLog::default());
    let client = modal_client(&mode, &log, &clock);

    assert_eq!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::Offline
    );
    assert_eq!(client.status(), LinkStatus::Offline);
    assert_eq!(log.connects.load(Ordering::SeqCst), 1);

    clock.advance(OFFLINE_RETRY_AFTER - Duration::from_millis(100));
    assert_eq!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::Offline
    );
    assert_eq!(
        log.connects.load(Ordering::SeqCst),
        1,
        "must not retry before 5s cooldown"
    );

    clock.advance(Duration::from_millis(100));
    *mode.lock().unwrap_or_else(PoisonError::into_inner) = 2;
    assert_eq!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::AccountUnavailable
    );
    assert_eq!(client.status(), LinkStatus::AccountUnavailable);
    assert_eq!(log.connects.load(Ordering::SeqCst), 2);

    clock.advance(Duration::from_secs(60));
    assert_eq!(
        client.search(&search_request("q"), &|| false),
        IndexAnswer::AccountUnavailable
    );
    assert_eq!(log.connects.load(Ordering::SeqCst), 2);

    *mode.lock().unwrap_or_else(PoisonError::into_inner) = 4;
    assert!(matches!(client.reconnect(), LinkStatus::Online { .. }));
    assert_eq!(log.connects.load(Ordering::SeqCst), 3);
}

#[test]
fn index_wire_cancel_keeps_pipe_open_and_drops_stale_generations() {
    let log = Arc::new(PipeLog::default());
    let log_c = Arc::clone(&log);
    let cancel_next_read = Arc::new(AtomicBool::new(false));
    let cancel_c = Arc::clone(&cancel_next_read);

    let client = IndexClient::with_connector(
        Box::new(move || {
            log_c.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ScriptedPipe {
                log: Arc::clone(&log_c),
                replies: VecDeque::from([
                    Ok(Response::VersionV1 {
                        generation: 1,
                        revision: 3,
                        build: "1.0.0".to_owned(),
                    }),
                    // Stale replies from cancelled generation 2 still sitting in the pipe.
                    Ok(Response::Hits {
                        generation: 2,
                        hits: vec![sample_hit(r"C:\stale", 0)],
                    }),
                    Ok(Response::Status {
                        generation: 2,
                        status: healthy_status(10),
                    }),
                    // Fresh replies for generation 3 (arriving Status-before-Hits to test order independence).
                    Ok(Response::Status {
                        generation: 3,
                        status: healthy_status(20),
                    }),
                    Ok(Response::Hits {
                        generation: 3,
                        hits: vec![sample_hit(r"C:\fresh", hit_flags::DIRECTORY)],
                    }),
                ]),
                cancel_on_read: Arc::clone(&cancel_c),
            }))
        }),
        FakeClock::new(),
    );

    assert!(matches!(client.on_summon(), LinkStatus::Online { .. }));
    assert_eq!(log.connects.load(Ordering::SeqCst), 1);

    // Cancel gen 2 mid-read: pipe MUST stay open!
    cancel_next_read.store(true, Ordering::SeqCst);
    assert_eq!(
        client.search(&search_request("stale"), &|| false),
        IndexAnswer::Cancelled
    );
    assert!(client.is_connected(), "cancel must never close the pipe");
    assert_eq!(log.drops.load(Ordering::SeqCst), 0);

    // Gen 3 reuses the same pipe, drops stale gen 2 frames, and returns gen 3 hits.
    let IndexAnswer::Hits { hits, status, .. } = client.search(&search_request("fresh"), &|| false)
    else {
        panic!("expected fresh gen 3 hits");
    };
    assert_eq!(log.connects.load(Ordering::SeqCst), 1);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, r"C:\fresh");
    assert!(hits[0].is_dir());
    assert_eq!(status.total_entries(), 20);
}

#[test]
fn index_wire_blocking_error_status_with_empty_hits_is_degraded() {
    let log = Arc::new(PipeLog::default());
    let log_c = Arc::clone(&log);
    let client = IndexClient::with_connector(
        Box::new(move || {
            Ok(Box::new(ScriptedPipe {
                log: Arc::clone(&log_c),
                replies: VecDeque::from([
                    Ok(Response::VersionV1 {
                        generation: 1,
                        revision: 3,
                        build: "1.0.0".to_owned(),
                    }),
                    // First query: empty hits + blocking error -> Degraded!
                    Ok(Response::Hits {
                        generation: 2,
                        hits: vec![],
                    }),
                    Ok(Response::Status {
                        generation: 2,
                        status: blocking_status("USN journal reset required"),
                    }),
                    // Second query: empty hits + healthy status -> true empty online Hits!
                    Ok(Response::Hits {
                        generation: 3,
                        hits: vec![],
                    }),
                    Ok(Response::Status {
                        generation: 3,
                        status: healthy_status(500),
                    }),
                ]),
                cancel_on_read: Arc::new(AtomicBool::new(false)),
            }))
        }),
        FakeClock::new(),
    );

    let degraded = client.search(&search_request("nothing"), &|| false);
    assert!(
        matches!(
            degraded,
            IndexAnswer::Degraded {
                ref hits,
                ref status,
                ..
            } if hits.is_empty() && status.has_blocking_error()
        ),
        "blocking error with empty hits must be Degraded, got {degraded:?}"
    );
    assert!(matches!(client.status(), LinkStatus::Degraded { .. }));

    let empty_online = client.search(&search_request("still_nothing"), &|| false);
    assert!(
        matches!(
            empty_online,
            IndexAnswer::Hits {
                ref hits,
                ref status,
                ..
            } if hits.is_empty() && !status.has_blocking_error()
        ),
        "healthy empty hits must be IndexAnswer::Hits, got {empty_online:?}"
    );
    assert!(matches!(client.status(), LinkStatus::Online { .. }));
}
