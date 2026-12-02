//! Integration tests for F8: single-instance wake IPC, tray lifecycle, atomic settings
//! store (`launch.toml`), corrupt preservation, and transactional hotkey rebinding.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vane_app::host::startup::{Singleton, WakeRelay, acquire_singleton};
use vane_app::resident::WakeServer;
use vane_app::resident::{
    AcquireOutcome, EndpointOwner, TrayBackend, TrayCommand, TrayController, TrayError,
    WAKE_ACK_RESPONSE, WAKE_SHOW_REQUEST, WakeClientConn, WakeCommand, WakeError, WakeListener,
    WakeServerConn, WakeTransport, acquire_or_wake, build_user_only_sddl, handle_wake_connection,
    parse_wake_ack, parse_wake_request, pipe_name_for_user, send_wake_to_existing,
};
use vane_app::settings::{
    AtomicCommitter, BackdropSetting, HotkeyBinding, HotkeyHandle, HotkeyKey, HotkeyModifiers,
    HotkeyRebinder, HotkeyRegError, HotkeyRegistrar, LaunchSettings, LoadOutcome, ProviderToggles,
    RebindError, RebindOutcome, SETTINGS_SCHEMA_VERSION, SettingsError, SettingsStore,
    ThemeSetting, WindowsReplaceAction, classify_replace_error,
};
use vane_ui::summon::{HostCommand, HostCommander};

// ---------------------------------------------------------------------------
// Deterministic in-memory WakeTransport for testing races, security & faults
// ---------------------------------------------------------------------------

struct MemoryPipeSlot {
    owner: EndpointOwner,
    stale: bool,
    incoming: VecDeque<MemoryConnServerSide>,
}

struct MemoryHub {
    state: Mutex<BTreeMap<String, MemoryPipeSlot>>,
    ready: Condvar,
    client_bytes_sent: AtomicUsize,
}

impl MemoryHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BTreeMap::new()),
            ready: Condvar::new(),
            client_bytes_sent: AtomicUsize::new(0),
        })
    }

    fn insert_stale_endpoint(&self, endpoint: &str, owner: EndpointOwner) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(
            endpoint.to_owned(),
            MemoryPipeSlot {
                owner,
                stale: true,
                incoming: VecDeque::new(),
            },
        );
    }

    fn insert_foreign_server(&self, endpoint: &str, foreign_owner: EndpointOwner) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(
            endpoint.to_owned(),
            MemoryPipeSlot {
                owner: foreign_owner,
                stale: false,
                incoming: VecDeque::new(),
            },
        );
    }
}

struct MemoryConnServerSide {
    client_owner: EndpointOwner,
    req_rx: mpsc::Receiver<Vec<u8>>,
    ack_tx: mpsc::Sender<Vec<u8>>,
}

impl WakeServerConn for MemoryConnServerSide {
    fn peer_owner(&self) -> Result<EndpointOwner, WakeError> {
        Ok(self.client_owner.clone())
    }

    fn read_bounded(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError> {
        let data = self
            .req_rx
            .recv_timeout(timeout)
            .map_err(|_| WakeError::AckTimedOut)?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }

    fn write_ack(&mut self, ack: &[u8], _timeout: Duration) -> Result<(), WakeError> {
        self.ack_tx
            .send(ack.to_vec())
            .map_err(|_| WakeError::StaleEndpoint)
    }
}

struct MemoryListener {
    hub: Arc<MemoryHub>,
    endpoint: String,
    stopped: Arc<AtomicBool>,
}

impl Drop for MemoryListener {
    fn drop(&mut self) {
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.endpoint);
        self.hub.ready.notify_all();
    }
}

impl WakeListener for MemoryListener {
    type Conn = MemoryConnServerSide;

    fn shutdown_signal(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stopped = Arc::clone(&self.stopped);
        let hub = Arc::clone(&self.hub);
        Arc::new(move || {
            stopped.store(true, Ordering::Release);
            hub.ready.notify_all();
        })
    }

    fn accept(&mut self, timeout: Duration) -> Result<Option<Self::Conn>, WakeError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(None);
            }
            if let Some(slot) = guard.get_mut(&self.endpoint)
                && let Some(conn) = slot.incoming.pop_front()
            {
                return Ok(Some(conn));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let (next_guard, wait_res) = self
                .hub
                .ready
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
            if wait_res.timed_out() {
                return Ok(None);
            }
        }
    }
}

struct MemoryClientConn {
    hub: Arc<MemoryHub>,
    server_owner: EndpointOwner,
    req_tx: mpsc::Sender<Vec<u8>>,
    ack_rx: mpsc::Receiver<Vec<u8>>,
}

impl WakeClientConn for MemoryClientConn {
    fn server_owner(&self) -> Result<EndpointOwner, WakeError> {
        Ok(self.server_owner.clone())
    }

    fn write_request(&mut self, frame: &[u8], _timeout: Duration) -> Result<(), WakeError> {
        self.hub
            .client_bytes_sent
            .fetch_add(frame.len(), Ordering::SeqCst);
        self.req_tx
            .send(frame.to_vec())
            .map_err(|_| WakeError::StaleEndpoint)
    }

    fn read_ack(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError> {
        let data = self
            .ack_rx
            .recv_timeout(timeout)
            .map_err(|_| WakeError::AckTimedOut)?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
}

struct MemoryWakeTransport {
    hub: Arc<MemoryHub>,
    owner: EndpointOwner,
}

impl MemoryWakeTransport {
    fn new(hub: Arc<MemoryHub>, owner: EndpointOwner) -> Self {
        Self { hub, owner }
    }
}

impl WakeTransport for MemoryWakeTransport {
    type Listener = MemoryListener;
    type Client = MemoryClientConn;

    fn current_owner(&self) -> Result<EndpointOwner, WakeError> {
        Ok(self.owner.clone())
    }

    fn bind_primary(
        &self,
        endpoint: &str,
        owner: &EndpointOwner,
    ) -> Result<Self::Listener, WakeError> {
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.contains_key(endpoint) {
            return Err(WakeError::AlreadyRunning);
        }
        guard.insert(
            endpoint.to_owned(),
            MemoryPipeSlot {
                owner: owner.clone(),
                stale: false,
                incoming: VecDeque::new(),
            },
        );
        Ok(MemoryListener {
            hub: Arc::clone(&self.hub),
            endpoint: endpoint.to_owned(),
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }

    fn connect_existing(
        &self,
        endpoint: &str,
        _timeout: Duration,
    ) -> Result<Self::Client, WakeError> {
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = guard.get_mut(endpoint) else {
            return Err(WakeError::StaleEndpoint);
        };
        if slot.stale {
            return Err(WakeError::StaleEndpoint);
        }
        let (req_tx, req_rx) = mpsc::channel();
        let (ack_tx, ack_rx) = mpsc::channel();
        let server_owner = slot.owner.clone();
        slot.incoming.push_back(MemoryConnServerSide {
            client_owner: self.owner.clone(),
            req_rx,
            ack_tx,
        });
        self.hub.ready.notify_all();
        Ok(MemoryClientConn {
            hub: Arc::clone(&self.hub),
            server_owner,
            req_tx,
            ack_rx,
        })
    }

    fn cleanup_stale(&self, endpoint: &str, _owner: &EndpointOwner) -> Result<(), WakeError> {
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.get(endpoint).is_some_and(|slot| slot.stale) {
            guard.remove(endpoint);
        }
        Ok(())
    }
}

fn alice_owner() -> EndpointOwner {
    EndpointOwner {
        user_sid: "S-1-5-21-1001-2002-3003-1001".to_owned(),
        session_id: 2,
    }
}

fn mallory_owner() -> EndpointOwner {
    EndpointOwner {
        user_sid: "S-1-5-21-1001-2002-3003-9999".to_owned(),
        session_id: 2,
    }
}

mod resident_store {
    use super::*;

    // ---------------------------------------------------------------------------
    // 1. Wake pipe security, concurrency, malformed wake & stale recovery tests
    // ---------------------------------------------------------------------------

    #[test]
    fn pipe_name_and_sddl_are_user_session_scoped_and_reject_unsafe_sids() {
        let owner = alice_owner();
        let pipe = pipe_name_for_user(&owner.user_sid, owner.session_id).expect("valid pipe");
        assert_eq!(pipe, r"\\.\pipe\vane-wake-S-1-5-21-1001-2002-3003-1001-s2");

        let sddl = build_user_only_sddl(&owner.user_sid).expect("valid SDDL");
        assert_eq!(sddl, "D:P(A;;GA;;;S-1-5-21-1001-2002-3003-1001)");
        assert!(!sddl.contains("WD") && !sddl.contains("AU") && !sddl.contains("BU"));

        // Reject traversal, empty, spaces, or SDDL injection payloads.
        for bad in [
            "",
            "../global",
            r"S-1-5\evil",
            "S-1-5)(A;;GA;;;WD",
            "everyone",
        ] {
            assert!(matches!(
                build_user_only_sddl(bad),
                Err(WakeError::InvalidOwnerSid)
            ));
        }
        assert!(matches!(
            pipe_name_for_user(r"..\pipe\global", 1),
            Err(WakeError::InvalidOwnerSid)
        ));
    }

    #[test]
    fn concurrent_starts_elect_one_primary_and_wake_existing_with_ack() {
        let hub = MemoryHub::new();
        let owner = alice_owner();
        let worker_count = 4usize;
        let barrier = Arc::new(Barrier::new(worker_count));
        let (wake_tx, wake_rx) = mpsc::channel();

        let mut handles = Vec::new();
        for _ in 0..worker_count {
            let hub = Arc::clone(&hub);
            let owner = owner.clone();
            let barrier = Arc::clone(&barrier);
            let wake_tx = wake_tx.clone();
            let on_wake = move |cmd| {
                let _ = wake_tx.send(cmd);
            };
            handles.push(thread::spawn(move || {
                let transport = MemoryWakeTransport::new(hub, owner);
                barrier.wait();
                acquire_or_wake(&transport, Duration::from_millis(500), on_wake)
            }));
        }

        let mut primaries = Vec::new();
        let mut woke_count = 0usize;
        for handle in handles {
            match handle
                .join()
                .expect("thread join")
                .expect("acquire_or_wake")
            {
                AcquireOutcome::Primary(server) => primaries.push(server),
                AcquireOutcome::WokeExisting => woke_count += 1,
            }
        }

        assert_eq!(
            primaries.len(),
            1,
            "exactly one instance must become primary"
        );
        assert_eq!(
            woke_count,
            worker_count - 1,
            "all other concurrent starts must wake the primary and exit cleanly"
        );

        for _ in 0..woke_count {
            let cmd = wake_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("primary must receive Show wake");
            assert_eq!(cmd, WakeCommand::Show);
        }

        // Dropping primary cleans up endpoint so a subsequent launch becomes primary again.
        drop(primaries);
        let fresh = MemoryWakeTransport::new(Arc::clone(&hub), owner);
        let next = acquire_or_wake(&fresh, Duration::from_millis(200), |_| {})
            .expect("re-acquire after primary exit");
        assert!(matches!(next, AcquireOutcome::Primary(_)));
    }

    #[test]
    fn client_verifies_server_sid_and_refuses_foreign_owner_without_sending() {
        let hub = MemoryHub::new();
        let alice = alice_owner();
        let endpoint = pipe_name_for_user(&alice.user_sid, alice.session_id).expect("pipe");
        hub.insert_foreign_server(&endpoint, mallory_owner());

        let transport = MemoryWakeTransport::new(Arc::clone(&hub), alice.clone());
        let result =
            send_wake_to_existing(&transport, &endpoint, &alice, Duration::from_millis(200));

        assert!(matches!(result, Err(WakeError::UntrustedServer)));
        assert_eq!(
            hub.client_bytes_sent.load(Ordering::SeqCst),
            0,
            "client must NEVER send bytes when server owner does not match"
        );
    }

    #[test]
    fn server_rejects_foreign_client_and_malformed_or_argv_wake_frames() {
        let expected = alice_owner();
        let timeout = Duration::from_millis(100);

        // 1. Foreign client SID is rejected before sending any ack.
        let (req_tx, req_rx) = mpsc::channel();
        let (ack_tx, ack_rx) = mpsc::channel();
        req_tx.send(WAKE_SHOW_REQUEST.to_vec()).expect("send req");
        let mut foreign_conn = MemoryConnServerSide {
            client_owner: mallory_owner(),
            req_rx,
            ack_tx,
        };
        let err = handle_wake_connection(&mut foreign_conn, &expected, timeout);
        assert!(matches!(err, Err(WakeError::UntrustedClient)));
        assert!(
            ack_rx.try_recv().is_err(),
            "foreign client must not receive an ack"
        );

        // 2. Malformed / arbitrary argv / oversized frames are rejected with zero ack.
        let bad_payloads: &[&[u8]] = &[
            b"",
            b"VANE1SHOW --exec calc.exe\n",
            b"VANE1SHOW\r\n",
            b"GARBAGE",
            b"0123456789abcdef0123456789",
        ];
        for payload in bad_payloads {
            let (req_tx, req_rx) = mpsc::channel();
            let (ack_tx, ack_rx) = mpsc::channel();
            req_tx.send(payload.to_vec()).expect("send bad payload");
            let mut conn = MemoryConnServerSide {
                client_owner: expected.clone(),
                req_rx,
                ack_tx,
            };
            let res = handle_wake_connection(&mut conn, &expected, timeout);
            assert!(
                matches!(res, Err(WakeError::MalformedRequest)),
                "payload {payload:?} must be rejected"
            );
            assert!(ack_rx.try_recv().is_err());
        }

        // 3. Valid exact Show frame succeeds and sends exact Ack.
        assert_eq!(
            parse_wake_request(WAKE_SHOW_REQUEST).expect("ok"),
            WakeCommand::Show
        );
        assert!(parse_wake_ack(WAKE_ACK_RESPONSE).is_ok());
        assert!(matches!(
            parse_wake_ack(b"VANE1BAD\n"),
            Err(WakeError::MalformedAck)
        ));
    }

    #[test]
    fn secondary_instance_exits_with_bounded_ack_timeout_when_server_hangs() {
        let hub = MemoryHub::new();
        let alice = alice_owner();
        let endpoint = pipe_name_for_user(&alice.user_sid, alice.session_id).expect("pipe");

        // Bind primary listener without pumping `accept` so server never sends an ack.
        let transport = MemoryWakeTransport::new(Arc::clone(&hub), alice.clone());
        let _hung_listener = transport
            .bind_primary(&endpoint, &alice)
            .expect("bind hung primary");

        let start = Instant::now();
        let outcome = acquire_or_wake(&transport, Duration::from_millis(60), |_| {});
        let elapsed = start.elapsed();

        assert!(matches!(outcome, Err(WakeError::AckTimedOut)));
        assert!(
            elapsed < Duration::from_secs(1),
            "secondary instance must abort promptly within bounded ack timeout (took {elapsed:?})"
        );
    }

    #[test]
    fn stale_or_abandoned_endpoint_recovers_cleanly_to_primary() {
        let hub = MemoryHub::new();
        let alice = alice_owner();
        let endpoint = pipe_name_for_user(&alice.user_sid, alice.session_id).expect("pipe");
        hub.insert_stale_endpoint(&endpoint, alice.clone());

        let transport = MemoryWakeTransport::new(Arc::clone(&hub), alice);
        let outcome = acquire_or_wake(&transport, Duration::from_millis(200), |_| {})
            .expect("stale endpoint should recover cleanly");
        assert!(matches!(outcome, AcquireOutcome::Primary(_)));
    }

    type AcceptWaits = Arc<Mutex<Vec<Duration>>>;

    /// Listener that records every requested `accept` timeout and blocks until it elapses or shutdown.
    struct ProbeListener {
        waits: AcceptWaits,
        stopped: Arc<(Mutex<bool>, Condvar)>,
        fail_accepts: bool,
    }

    impl WakeListener for ProbeListener {
        type Conn = MemoryConnServerSide;

        fn shutdown_signal(&self) -> Arc<dyn Fn() + Send + Sync> {
            let stopped = Arc::clone(&self.stopped);
            Arc::new(move || {
                *stopped.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
                stopped.1.notify_all();
            })
        }

        fn accept(&mut self, timeout: Duration) -> Result<Option<Self::Conn>, WakeError> {
            self.waits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(timeout);
            if self.fail_accepts {
                return Err(WakeError::Io(io::Error::other("probe accept failure")));
            }
            let guard = self
                .stopped
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let _ = self
                .stopped
                .1
                .wait_timeout_while(guard, timeout, |stopped| !*stopped)
                .unwrap_or_else(PoisonError::into_inner);
            Ok(None)
        }
    }

    fn start_probe_server(fail_accepts: bool) -> Result<(WakeServer, AcceptWaits), WakeError> {
        let waits = Arc::new(Mutex::new(Vec::new()));
        let listener = ProbeListener {
            waits: Arc::clone(&waits),
            stopped: Arc::new((Mutex::new(false), Condvar::new())),
            fail_accepts,
        };
        let owner = alice_owner();
        let endpoint = pipe_name_for_user(&owner.user_sid, owner.session_id)?;
        let server = WakeServer::start(
            listener,
            endpoint,
            owner,
            Duration::from_millis(100),
            |_| {},
        )?;
        Ok((server, waits))
    }

    #[test]
    fn idle_wake_server_blocks_for_at_least_one_second_per_accept() {
        let (server, waits) = start_probe_server(false).expect("probe server");
        thread::sleep(Duration::from_millis(250));
        drop(server);
        let recorded = waits.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert!(!recorded.is_empty(), "server loop must call accept");
        assert!(
            recorded.iter().all(|wait| *wait >= Duration::from_secs(1)),
            "idle accept must wait >= 1 s so the listener costs <= 1 wakeup/s, got {recorded:?}"
        );
    }

    #[test]
    fn failing_accept_backs_off_instead_of_spinning() {
        let (server, waits) = start_probe_server(true).expect("probe server");
        thread::sleep(Duration::from_millis(400));
        drop(server);
        let calls = waits.lock().unwrap_or_else(PoisonError::into_inner).len();
        assert!(
            calls <= 8,
            "persistent accept errors must back off, saw {calls} accept calls in 400 ms"
        );
    }

    #[test]
    fn startup_wiring_wakes_existing_primary_and_second_launch_exits_cleanly() {
        let hub = MemoryHub::new();
        let owner = alice_owner();
        let first_relay = WakeRelay::new();
        let (commander, commands) = HostCommander::channel(4);
        first_relay.attach(commander);

        let primary_transport = MemoryWakeTransport::new(Arc::clone(&hub), owner.clone());
        let primary = acquire_singleton(&primary_transport, &first_relay);
        assert!(!primary.should_exit(), "first launch becomes the resident");
        assert!(matches!(primary, Singleton::Primary(_)));

        let second_relay = WakeRelay::new();
        let second_transport = MemoryWakeTransport::new(Arc::clone(&hub), owner);
        let second = acquire_singleton(&second_transport, &second_relay);
        assert!(matches!(second, Singleton::WokeExisting));
        assert!(
            second.should_exit(),
            "second launch must exit without a host"
        );

        let command = commands
            .recv_blocking()
            .expect("primary resident receives the wake as a summon command");
        assert!(matches!(command, HostCommand::Summon { .. }), "{command:?}");
        assert!(commands.try_recv().is_err(), "exactly one summon per wake");

        drop(primary);
        let third_transport = MemoryWakeTransport::new(hub, alice_owner());
        let third = acquire_singleton(&third_transport, &WakeRelay::new());
        assert!(
            matches!(third, Singleton::Primary(_)),
            "primary exit releases the endpoint for the next launch"
        );
    }

    #[test]
    fn wake_arriving_before_resident_ready_is_replayed_on_attach() {
        let relay = WakeRelay::new();
        relay.on_wake(WakeCommand::Show);
        relay.on_wake(WakeCommand::Show);
        let (commander, commands) = HostCommander::channel(4);
        relay.attach(commander);
        assert!(matches!(
            commands.try_recv(),
            Ok(HostCommand::Summon { .. })
        ));
        assert!(
            commands.try_recv().is_err(),
            "early wakes coalesce into a single summon"
        );
        relay.on_wake(WakeCommand::Show);
        assert!(matches!(
            commands.try_recv(),
            Ok(HostCommand::Summon { .. })
        ));
    }

    // ---------------------------------------------------------------------------
    // 2. System tray lifecycle tests (`TaskbarCreated`, menu dispatch, drop)
    // ---------------------------------------------------------------------------

    #[derive(Default)]
    struct FakeTrayBackend {
        events: Vec<String>,
        fail_next_add: bool,
    }

    impl TrayBackend for FakeTrayBackend {
        fn add_icon(&mut self, tooltip: &str) -> Result<(), TrayError> {
            if self.fail_next_add {
                self.fail_next_add = false;
                return Err(TrayError::AddFailed("simulated shell failure".to_owned()));
            }
            self.events.push(format!("add:{tooltip}"));
            Ok(())
        }

        fn remove_icon(&mut self) -> Result<(), TrayError> {
            self.events.push("remove".to_owned());
            Ok(())
        }
    }

    #[test]
    fn tray_controller_handles_add_taskbar_created_menu_dispatch_and_drop_remove() {
        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&dispatched);

        let mut controller = TrayController::new(FakeTrayBackend::default(), "Vane", move |cmd| {
            sink.lock().expect("dispatched lock").push(cmd);
        })
        .expect("initial tray add");

        assert!(controller.is_icon_present());
        assert_eq!(controller.add_count(), 1);
        assert_eq!(controller.readd_count(), 0);

        // Simulate Explorer restart broadcasting `TaskbarCreated` twice.
        controller
            .handle_taskbar_created()
            .expect("re-add on first Explorer restart");
        controller
            .handle_taskbar_created()
            .expect("re-add on second Explorer restart");
        assert_eq!(controller.add_count(), 3);
        assert_eq!(controller.readd_count(), 2);

        // Dispatch all three required tray commands and verify HostCommand / menu ID mapping.
        for cmd in [TrayCommand::Open, TrayCommand::Settings, TrayCommand::Quit] {
            assert_eq!(TrayCommand::from_menu_id(cmd.menu_id()), Some(cmd));
            controller.dispatch_command(cmd);
        }
        assert_eq!(TrayCommand::from_menu_id(9999), None);
        let now = Instant::now();
        assert_eq!(
            TrayCommand::Open.to_host_command(now),
            Some(HostCommand::Summon { received_at: now })
        );
        assert_eq!(TrayCommand::Settings.to_host_command(now), None);
        assert_eq!(
            TrayCommand::Quit.to_host_command(now),
            Some(HostCommand::Quit)
        );
        assert_eq!(controller.last_command(), Some(TrayCommand::Quit));
        assert_eq!(
            *dispatched.lock().expect("dispatched lock"),
            vec![TrayCommand::Open, TrayCommand::Settings, TrayCommand::Quit]
        );

        // Explicit remove is idempotent, and Drop does not double-remove.
        controller.remove().expect("first remove");
        assert!(!controller.is_icon_present());
        controller.remove().expect("idempotent second remove");
        assert_eq!(
            controller.backend().events,
            vec!["add:Vane", "add:Vane", "add:Vane", "remove"]
        );
        drop(controller);

        // Dropping an active controller automatically removes its icon.
        let shared_removes = Arc::new(AtomicUsize::new(0));
        struct DropSpy(Arc<AtomicUsize>);
        impl TrayBackend for DropSpy {
            fn add_icon(&mut self, _tooltip: &str) -> Result<(), TrayError> {
                Ok(())
            }
            fn remove_icon(&mut self) -> Result<(), TrayError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        {
            let _active = TrayController::new(DropSpy(Arc::clone(&shared_removes)), "Vane", |_| {})
                .expect("drop spy add");
        }
        assert_eq!(shared_removes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tray_modal_menu_allows_nested_reentry_and_handles_destroy_without_aliasing_ub() {
        use std::cell::RefCell;
        use vane_app::resident::run_modal_menu_without_borrow;

        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&dispatched);
        let controller = TrayController::new(FakeTrayBackend::default(), "Vane", move |cmd| {
            sink.lock().expect("dispatched").push(cmd);
        })
        .expect("init modal tray");
        let slot = RefCell::new(Some(controller));

        let chosen = run_modal_menu_without_borrow(&slot, || {
            let mut guard = slot
                .try_borrow_mut()
                .expect("no outer borrow held across modal menu");
            guard
                .as_mut()
                .expect("controller live")
                .handle_taskbar_created()
                .expect("nested TaskbarCreated succeeds");
            Some(TrayCommand::Settings)
        });
        assert_eq!(chosen, Some(TrayCommand::Settings));
        assert_eq!(
            *dispatched.lock().expect("dispatched"),
            vec![TrayCommand::Settings]
        );
        assert_eq!(slot.borrow().as_ref().expect("live").readd_count(), 1);

        let after_destroy = run_modal_menu_without_borrow(&slot, || {
            let _ = slot.borrow_mut().take();
            Some(TrayCommand::Quit)
        });
        assert_eq!(after_destroy, None);
        assert_eq!(
            *dispatched.lock().expect("dispatched"),
            vec![TrayCommand::Settings]
        );
    }

    // ---------------------------------------------------------------------------
    // 3. Atomic settings store & corrupt file preservation tests
    // ---------------------------------------------------------------------------

    #[test]
    fn settings_store_defaults_absent_and_roundtrips_atomic_save() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let store = SettingsStore::new(path.clone());

        let initial = store.load().expect("load absent");
        assert_eq!(initial, LoadOutcome::Defaults(LaunchSettings::default()));
        assert!(
            !path.exists(),
            "loading absent settings must not write a file until explicit save"
        );

        let custom = LaunchSettings {
            schema_version: SETTINGS_SCHEMA_VERSION,
            theme: ThemeSetting::Dark,
            backdrop: BackdropSetting::Mica,
            reduce_motion: true,
            hotkey: "Ctrl+Shift+K".parse().expect("valid hotkey"),
            providers: ProviderToggles {
                index: true,
                files: true,
                apps: false,
                windows: true,
                calculator: true,
                content: false,
            },
            roots: vec![dir.path().to_path_buf()],
        };

        store.save(&custom).expect("atomic save");
        assert_eq!(store.load().expect("reload"), LoadOutcome::Loaded(custom));

        // Confirm zero lingering temp files in the settings directory after atomic replace.
        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("launch.toml")]);
    }

    #[test]
    fn settings_store_atomic_save_preserves_target_on_commit_failure() {
        assert_eq!(
            classify_replace_error(2),
            WindowsReplaceAction::FallbackMoveFileEx
        );
        assert_eq!(
            classify_replace_error(1),
            WindowsReplaceAction::FallbackMoveFileEx
        );
        assert_eq!(
            classify_replace_error(50),
            WindowsReplaceAction::FallbackMoveFileEx
        );
        assert_eq!(
            classify_replace_error(1177),
            WindowsReplaceAction::KeepBothFiles
        );
        assert_eq!(
            classify_replace_error(1175),
            WindowsReplaceAction::AbortKeepTarget(1175)
        );
        assert_eq!(
            classify_replace_error(1176),
            WindowsReplaceAction::AbortKeepTarget(1176)
        );

        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let good_store = SettingsStore::new(path.clone());
        let original = LaunchSettings {
            theme: ThemeSetting::Light,
            ..LaunchSettings::default()
        };
        good_store.save(&original).expect("seed initial settings");
        let original_bytes = fs::read(&path).expect("read original bytes");

        struct FailingCommitter;
        impl AtomicCommitter for FailingCommitter {
            fn commit_temp(&self, temp_path: &Path, _: &Path) -> Result<(), SettingsError> {
                assert!(temp_path.is_file(), "temp file must be flushed first");
                Err(SettingsError::ReplaceFailed {
                    code: 1176,
                    source: io::Error::other("simulated replace failure"),
                })
            }
        }
        let crash_store = SettingsStore::with_committer(path.clone(), Arc::new(FailingCommitter));
        let mut updated = original;
        updated.theme = ThemeSetting::Dark;
        let err = crash_store.save(&updated);
        assert!(matches!(
            err,
            Err(SettingsError::ReplaceFailed { code: 1176, .. })
        ));
        assert_eq!(
            fs::read(&path).expect("original intact"),
            original_bytes,
            "failed atomic replace must never overwrite or corrupt original file"
        );
        let left_entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(
            left_entries,
            vec![std::ffi::OsString::from("launch.toml")],
            "failed replace (non-1177) must remove its temp file"
        );
    }

    #[test]
    fn settings_store_replace_error_1177_preserves_both_files() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let good_store = SettingsStore::new(path.clone());
        let original = LaunchSettings {
            theme: ThemeSetting::Light,
            ..LaunchSettings::default()
        };
        good_store.save(&original).expect("seed initial settings");
        let original_bytes = fs::read(&path).expect("read original bytes");

        struct PreserveBothCommitter;
        impl AtomicCommitter for PreserveBothCommitter {
            fn commit_temp(
                &self,
                temp_path: &Path,
                target_path: &Path,
            ) -> Result<(), SettingsError> {
                Err(SettingsError::ReplacePreservedBoth {
                    target: target_path.to_path_buf(),
                    replacement: temp_path.to_path_buf(),
                })
            }
        }
        let store_1177 = SettingsStore::with_committer(path, Arc::new(PreserveBothCommitter));
        let mut updated = original;
        updated.theme = ThemeSetting::Dark;
        let err = store_1177
            .save(&updated)
            .expect_err("must return 1177 error");
        match err {
            SettingsError::ReplacePreservedBoth {
                target,
                replacement,
            } => {
                assert!(target.is_file(), "target file must stay intact on 1177");
                assert!(
                    replacement.is_file(),
                    "replacement file must NOT be deleted on 1177"
                );
                assert_eq!(fs::read(&target).expect("read target"), original_bytes);
            }
            other => panic!("expected ReplacePreservedBoth, got {other:?}"),
        }
    }

    #[test]
    fn settings_store_preserves_corrupt_and_unsupported_files_without_overwriting_until_save() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let store = SettingsStore::new(path.clone());

        // 1. Corrupt TOML syntax is renamed aside untouched; live path stays absent until explicit save.
        let corrupt_raw = b"schema_version = 1\n[broken = = =";
        fs::write(&path, corrupt_raw).expect("write corrupt toml");
        let outcome = store.load().expect("non-fatal corrupt recovery");
        let backup_1 = match outcome {
            LoadOutcome::CorruptPreserved {
                backup_path,
                defaults,
                reason,
            } => {
                assert_eq!(defaults, LaunchSettings::default());
                assert!(!reason.is_empty());
                assert_eq!(
                    fs::read(&backup_path).expect("read preserved backup"),
                    corrupt_raw
                );
                assert!(
                    !path.exists(),
                    "corrupt recovery must NOT write a replacement launch.toml until explicit save"
                );
                backup_path
            }
            other => panic!("expected CorruptPreserved, got {other:?}"),
        };

        // 2. Unsupported future schema version is also preserved cleanly without overwriting backup_1.
        let future_schema = b"schema_version = 99\ntheme = \"dark\"\n";
        fs::write(&path, future_schema).expect("write unsupported schema");
        let outcome_2 = store.load().expect("unsupported schema recovery");
        let backup_2 = match outcome_2 {
            LoadOutcome::CorruptPreserved { backup_path, .. } => {
                assert_ne!(backup_path, backup_1, "must never overwrite prior backup");
                assert_eq!(
                    fs::read(&backup_path).expect("read backup 2"),
                    future_schema
                );
                assert_eq!(
                    fs::read(&backup_1).expect("backup 1 still intact"),
                    corrupt_raw
                );
                assert!(!path.exists());
                backup_path
            }
            other => panic!("expected CorruptPreserved for schema 99, got {other:?}"),
        };

        // 3. Explicit save writes clean v1 launch.toml while keeping both corrupt backups intact.
        let fresh = LaunchSettings {
            theme: ThemeSetting::Dark,
            ..LaunchSettings::default()
        };
        store.save(&fresh).expect("explicit save after recovery");
        assert_eq!(
            store.load().expect("load saved"),
            LoadOutcome::Loaded(fresh)
        );
        assert!(backup_1.is_file() && backup_2.is_file());
    }

    // ---------------------------------------------------------------------------
    // 4. Transactional hotkey rebind tests
    // ---------------------------------------------------------------------------

    #[derive(Debug, PartialEq, Eq)]
    enum RegEvent {
        Register(HotkeyHandle, HotkeyBinding),
        Unregister(HotkeyHandle),
    }

    struct FakeHotkeyRegistrar {
        next_id: i32,
        active: BTreeMap<HotkeyHandle, HotkeyBinding>,
        blocked: Vec<HotkeyBinding>,
        events: Vec<RegEvent>,
    }

    impl FakeHotkeyRegistrar {
        fn new() -> Self {
            Self {
                next_id: 1,
                active: BTreeMap::new(),
                blocked: Vec::new(),
                events: Vec::new(),
            }
        }

        fn block(&mut self, binding: HotkeyBinding) {
            self.blocked.push(binding);
        }
    }

    impl HotkeyRegistrar for FakeHotkeyRegistrar {
        fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
            binding.validate()?;
            if self.blocked.contains(&binding) || self.active.values().any(|b| *b == binding) {
                return Err(HotkeyRegError::AlreadyRegistered);
            }
            let handle = HotkeyHandle(self.next_id);
            self.next_id += 1;
            self.active.insert(handle, binding);
            self.events.push(RegEvent::Register(handle, binding));
            Ok(handle)
        }

        fn unregister(&mut self, handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
            if self.active.remove(&handle).is_none() {
                return Err(HotkeyRegError::OsError(1419));
            }
            self.events.push(RegEvent::Unregister(handle));
            Ok(())
        }
    }

    #[test]
    fn transactional_hotkey_rebind_registers_new_before_retiring_old_and_keeps_last_on_failure() {
        let dir = TempDir::new().expect("temp dir");
        let store = SettingsStore::new(dir.path().join("launch.toml"));
        let mut settings = LaunchSettings::default();
        store.save(&settings).expect("save initial settings");

        let mut registrar = FakeHotkeyRegistrar::new();
        let initial = HotkeyBinding::primary_default();
        let conflicted: HotkeyBinding = "Ctrl+Alt+F12".parse().expect("valid chord");
        let working_new: HotkeyBinding = "Ctrl+Alt+Space".parse().expect("valid fallback");
        registrar.block(conflicted);

        let mut rebinder =
            HotkeyRebinder::register_initial(&mut registrar, initial).expect("initial register");
        let initial_handle = rebinder.active_handle().expect("initial handle");

        // 1. Conflicted rebind fails cleanly: old hotkey stays registered and launch.toml is untouched!
        let err = rebinder.rebind_and_save(&mut registrar, &store, &mut settings, conflicted);
        assert!(matches!(
            err,
            Err(RebindError::RegisterFailed {
                attempted,
                kept,
                source: HotkeyRegError::AlreadyRegistered,
            }) if attempted == conflicted && kept == Some(initial)
        ));
        assert_eq!(rebinder.active_binding(), initial);
        assert_eq!(registrar.active.get(&initial_handle), Some(&initial));
        assert_eq!(settings.hotkey, initial);
        assert_eq!(
            store.load().expect("disk unchanged"),
            LoadOutcome::Loaded(settings.clone())
        );

        // 2. Invalid binding (zero modifiers) is also rejected without touching old hotkey.
        let bare_space = HotkeyBinding {
            modifiers: HotkeyModifiers::default(),
            key: HotkeyKey::Space,
        };
        assert!(matches!(
            rebinder.rebind_and_save(&mut registrar, &store, &mut settings, bare_space),
            Err(RebindError::RegisterFailed {
                source: HotkeyRegError::InvalidBinding,
                ..
            })
        ));

        // 3. Rebinding to the already-active shortcut is a safe no-op.
        assert_eq!(
            rebinder
                .rebind_and_save(&mut registrar, &store, &mut settings, initial)
                .expect("unchanged"),
            RebindOutcome::Unchanged(initial)
        );

        // 4. Successful rebind registers new BEFORE unregistering old and persists atomically!
        registrar.events.clear();
        let outcome = rebinder
            .rebind_and_save(&mut registrar, &store, &mut settings, working_new)
            .expect("rebind should succeed");
        assert_eq!(
            outcome,
            RebindOutcome::Rebound {
                previous: initial,
                active: working_new,
            }
        );
        let new_handle = rebinder.active_handle().expect("new handle");
        assert_ne!(new_handle, initial_handle);
        assert_eq!(
            registrar.events,
            vec![
                RegEvent::Register(new_handle, working_new),
                RegEvent::Unregister(initial_handle),
            ],
            "new hotkey MUST be registered BEFORE old hotkey is unregistered"
        );
        assert_eq!(registrar.active.len(), 1);
        assert_eq!(registrar.active.get(&new_handle), Some(&working_new));
        assert_eq!(
            store.load().expect("persisted"),
            LoadOutcome::Loaded(settings)
        );
    }

    #[test]
    fn transactional_hotkey_rebind_rolls_back_new_slot_if_settings_save_fails() {
        struct AlwaysFailCommitter;
        impl AtomicCommitter for AlwaysFailCommitter {
            fn commit_temp(
                &self,
                _temp_path: &Path,
                _target_path: &Path,
            ) -> Result<(), SettingsError> {
                Err(SettingsError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated disk error",
                )))
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let good_store = SettingsStore::new(path.clone());
        let mut settings = LaunchSettings::default();
        good_store.save(&settings).expect("seed good settings");

        let failing_store = SettingsStore::with_committer(path, Arc::new(AlwaysFailCommitter));
        let mut registrar = FakeHotkeyRegistrar::new();
        let initial = HotkeyBinding::primary_default();
        let candidate: HotkeyBinding = "Ctrl+Shift+Space".parse().expect("valid chord");

        let mut rebinder =
            HotkeyRebinder::register_initial(&mut registrar, initial).expect("initial register");
        let initial_handle = rebinder.active_handle().expect("initial handle");
        registrar.events.clear();

        let err =
            rebinder.rebind_and_save(&mut registrar, &failing_store, &mut settings, candidate);
        assert!(matches!(
            err,
            Err(RebindError::PersistFailed { attempted, kept, .. })
                if attempted == candidate && kept == Some(initial)
        ));

        // Verify replacement slot was registered and rolled back while old handle stayed live!
        assert_eq!(rebinder.active_binding(), initial);
        assert_eq!(rebinder.active_handle(), Some(initial_handle));
        assert_eq!(registrar.active.len(), 1);
        assert_eq!(registrar.active.get(&initial_handle), Some(&initial));
        assert_eq!(settings.hotkey, initial);
        assert_eq!(registrar.events.len(), 2);
        assert!(matches!(registrar.events[0], RegEvent::Register(_, b) if b == candidate));
        assert!(matches!(registrar.events[1], RegEvent::Unregister(h) if h != initial_handle));
    }

    #[test]
    fn settings_store_preserves_unknown_field_and_oversized_files_without_overwriting() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("launch.toml");
        let store = SettingsStore::new(path.clone());

        // 1. Unknown TOML field rejected by `deny_unknown_fields` and preserved untouched.
        let unknown_field = b"schema_version = 1\ntypo_setting = true\n";
        fs::write(&path, unknown_field).expect("write unknown field");
        match store.load().expect("unknown field recovery") {
            LoadOutcome::CorruptPreserved { backup_path, .. } => {
                assert_eq!(fs::read(&backup_path).expect("read backup"), unknown_field);
                assert!(!path.exists());
            }
            other => panic!("expected CorruptPreserved, got {other:?}"),
        }

        // 2. Oversized file (> MAX_SETTINGS_BYTES) preserved without loading unbounded memory.
        let huge = vec![b'#'; vane_app::settings::MAX_SETTINGS_BYTES + 128];
        fs::write(&path, &huge).expect("write oversized file");
        match store.load().expect("oversized recovery") {
            LoadOutcome::CorruptPreserved { backup_path, .. } => {
                assert_eq!(
                    fs::read(&backup_path).expect("read huge backup").len(),
                    huge.len()
                );
                assert!(!path.exists());
            }
            other => panic!("expected CorruptPreserved for oversized file, got {other:?}"),
        }
    }
}
