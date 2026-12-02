//! Summon-time window catalog refresh and hide-time release through the resident search pump
//! (`cargo test -p vane-app --test summon_refresh`).

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vane_app::catalog::windows::{
    LiveWindowState, OpenWindow, SwitchError, WindowBackend, WindowIdentity,
};
use vane_app::catalog::{AppCatalog, AppDiscoveryBackend, RawApp, WindowCatalog};
use vane_app::host::focus::FocusError;
use vane_app::host::wiring::{
    ResidentSearchProvider, SearchMsg, catalog_refresh_notifier, run_search_pump,
};
use vane_app::index::IndexClient;
use vane_app::local::roots::ApprovedRoots;
use vane_app::local::{FileRouter, LocalFiles};
use vane_app::search::{SearchPatch, SearchProvider};
use vane_app::settings::ProviderToggles;
use vane_core::query::{Intent, Revision, Scope, WindowId};
use vane_ui::summon::{PanelUpdate, PanelUpdateReceiver, PanelUpdater};

/// Window backend whose open-window list and enumeration latency tests control.
struct TestWindows {
    windows: Mutex<Vec<OpenWindow>>,
    enumerations: AtomicUsize,
    delay: Mutex<Duration>,
}

impl TestWindows {
    fn new(titles: &[&str]) -> Arc<Self> {
        let backend = Arc::new(Self {
            windows: Mutex::new(Vec::new()),
            enumerations: AtomicUsize::new(0),
            delay: Mutex::new(Duration::ZERO),
        });
        for title in titles {
            backend.open(title);
        }
        backend
    }

    fn open(&self, title: &str) {
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let index = windows.len();
        let hwnd = 0x1000 + index as u64;
        windows.push(OpenWindow {
            identity: WindowIdentity {
                hwnd: WindowId(hwnd),
                pid: 4000 + index as u32,
                process_start_ticks: Some(hwnd),
                process_image: Some(format!("c:/apps/win{hwnd}.exe")),
            },
            title: title.to_owned(),
            app_name: "tester".to_owned(),
        });
    }

    fn set_delay(&self, delay: Duration) {
        *self.delay.lock().unwrap_or_else(PoisonError::into_inner) = delay;
    }

    fn enumerations(&self) -> usize {
        self.enumerations.load(Ordering::SeqCst)
    }
}

impl WindowBackend for TestWindows {
    fn enumerate_windows(&self, _exclude_pid: u32) -> Vec<OpenWindow> {
        self.enumerations.fetch_add(1, Ordering::SeqCst);
        let delay = *self.delay.lock().unwrap_or_else(PoisonError::into_inner);
        thread::sleep(delay);
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn inspect_window(&self, _hwnd: WindowId) -> Option<LiveWindowState> {
        None
    }

    fn restore_minimized(&self, _hwnd: WindowId) -> Result<(), SwitchError> {
        Ok(())
    }

    fn activate_window(&self, _hwnd: WindowId) -> Result<(), FocusError> {
        Ok(())
    }
}

struct NoApps;

impl AppDiscoveryBackend for NoApps {
    fn discover(&self) -> Vec<RawApp> {
        Vec::new()
    }
}

/// Wraps the production provider to count searches while forwarding every provider hook.
struct CountingProvider {
    inner: ResidentSearchProvider,
    searches: AtomicUsize,
}

impl SearchProvider for CountingProvider {
    fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
        self.searches.fetch_add(1, Ordering::SeqCst);
        self.inner.search(intent, cancel, emit);
    }

    fn on_summon(&self) {
        self.inner.on_summon();
    }
}

struct PumpHarness {
    windows: Arc<TestWindows>,
    catalog: Arc<WindowCatalog>,
    provider: Arc<CountingProvider>,
    search_tx: Option<mpsc::SyncSender<SearchMsg>>,
    updates: PanelUpdateReceiver,
    pump: Option<JoinHandle<()>>,
}

impl PumpHarness {
    fn spawn(titles: &[&str]) -> io::Result<Self> {
        let windows = TestWindows::new(titles);
        let apps = Arc::new(AppCatalog::with_backend(Arc::new(NoApps))?);
        let catalog = Arc::new(WindowCatalog::with_backend(
            Arc::clone(&windows) as Arc<dyn WindowBackend>,
            1,
        )?);
        assert!(catalog.refresh_blocking(Duration::from_secs(2)));

        let file_router = Arc::new(FileRouter::new(
            IndexClient::service(),
            LocalFiles::new(ApprovedRoots::new(Vec::<PathBuf>::new())),
        ));
        let toggles = ProviderToggles {
            index: false,
            files: false,
            content: false,
            ..ProviderToggles::default()
        };
        let provider = Arc::new(CountingProvider {
            inner: ResidentSearchProvider::new(
                Arc::clone(&file_router),
                apps,
                Arc::clone(&catalog),
                Arc::new(RwLock::new(toggles)),
            ),
            searches: AtomicUsize::new(0),
        });

        let (search_tx, search_rx) = mpsc::sync_channel::<SearchMsg>(16);
        catalog.set_refresh_listener(catalog_refresh_notifier(&search_tx));
        let (updater, updates) = PanelUpdater::channel(64);
        let pump_provider = Arc::clone(&provider);
        let pump = thread::spawn(move || {
            run_search_pump(search_rx, pump_provider, file_router, toggles, updater);
        });
        Ok(Self {
            windows,
            catalog,
            provider,
            search_tx: Some(search_tx),
            updates,
            pump: Some(pump),
        })
    }

    fn send(&self, msg: SearchMsg) {
        // A dead pump surfaces as a missing update in the calling test's assertion.
        if let Some(tx) = &self.search_tx {
            let _ = tx.send(msg);
        }
    }

    fn query(&self, revision: u64, raw: &str) {
        self.send(SearchMsg::Query {
            revision: Revision(revision),
            raw: raw.to_owned(),
            scope: Scope::All,
        });
    }

    /// Wait for a `Found` update for `revision` whose rows satisfy `accept`.
    fn wait_found(
        &self,
        revision: u64,
        timeout: Duration,
        accept: impl Fn(&vane_core::rank::Found) -> bool,
    ) -> Option<vane_core::rank::Found> {
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(update) = self.updates.try_recv() else {
                thread::sleep(remaining.min(Duration::from_millis(5)));
                continue;
            };
            if let PanelUpdate::Found {
                revision: seen,
                found,
            } = update
                && seen == Revision(revision)
                && accept(&found)
            {
                return Some(found);
            }
        }
        None
    }

    fn drain_updates(&self) -> usize {
        let mut count = 0;
        while self.updates.try_recv().is_ok() {
            count += 1;
        }
        count
    }
}

impl Drop for PumpHarness {
    fn drop(&mut self) {
        // The catalog listener owns a sender clone; release it so the pump channel can close.
        self.catalog.set_refresh_listener(Arc::new(|| {}));
        self.search_tx = None;
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

fn has_window(found: &vane_core::rank::Found, title: &str) -> bool {
    found.windows.iter().any(|item| item.title == title)
}

#[test]
fn summon_refreshes_window_catalog_and_surfaces_newly_opened_windows() {
    let harness = PumpHarness::spawn(&["Design Notes"]).expect("harness");
    harness.send(SearchMsg::PanelSummoned);
    harness.query(1, "roadmap");
    let first = harness
        .wait_found(1, Duration::from_secs(3), |_| true)
        .expect("first results");
    assert!(!has_window(&first, "Roadmap Review"));

    // A window opens after Vane started; the next summon must pick it up without a manual rescan.
    harness.windows.open("Roadmap Review");
    let before = harness.windows.enumerations();
    harness.send(SearchMsg::PanelSummoned);
    let refreshed = harness.wait_found(1, Duration::from_secs(3), |found| {
        has_window(found, "Roadmap Review")
    });
    assert!(
        refreshed.is_some(),
        "summon must refresh the catalog and push the new window to the open panel"
    );
    assert!(harness.windows.enumerations() > before);
}

#[test]
fn slow_catalog_refresh_never_blocks_the_search_pump() {
    let harness = PumpHarness::spawn(&["Design Notes"]).expect("harness");
    harness.windows.set_delay(Duration::from_millis(600));
    harness.send(SearchMsg::PanelSummoned);
    let started = Instant::now();
    harness.query(2, "design");
    let found = harness.wait_found(2, Duration::from_millis(400), |found| {
        has_window(found, "Design Notes")
    });
    assert!(
        found.is_some(),
        "queries must be served from the cached snapshot while a refresh is in flight"
    );
    assert!(started.elapsed() < Duration::from_millis(400));
}

#[test]
fn rapid_summons_coalesce_into_a_bounded_number_of_refreshes() {
    let harness = PumpHarness::spawn(&["Design Notes"]).expect("harness");
    harness.windows.set_delay(Duration::from_millis(60));
    let before = harness.windows.enumerations();
    for _ in 0..12 {
        harness.send(SearchMsg::PanelSummoned);
    }
    thread::sleep(Duration::from_millis(500));
    let extra = harness.windows.enumerations() - before;
    assert!(extra >= 1, "a summon must trigger a refresh (saw {extra})");
    assert!(
        extra <= 3,
        "12 rapid summons must coalesce into one in-flight plus one trailing refresh (saw {extra})"
    );
}

#[test]
fn catalog_refresh_while_hidden_pushes_nothing_to_the_panel() {
    let harness = PumpHarness::spawn(&["Design Notes"]).expect("harness");
    harness.send(SearchMsg::PanelSummoned);
    harness.query(1, "design");
    assert!(
        harness
            .wait_found(1, Duration::from_secs(3), |_| true)
            .is_some()
    );
    harness.send(SearchMsg::PanelHidden);
    thread::sleep(Duration::from_millis(50));
    harness.drain_updates();

    harness.windows.open("Design Review");
    assert!(harness.catalog.refresh_blocking(Duration::from_secs(2)));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        harness.drain_updates(),
        0,
        "a hidden launcher must not receive result pushes"
    );
}

#[test]
fn hiding_releases_cached_rows_so_the_same_query_searches_again() {
    // No summons here: a summon's catalog refresh would add searches and mask the cache check.
    let harness = PumpHarness::spawn(&["Design Notes"]).expect("harness");
    harness.query(1, "design");
    assert!(
        harness
            .wait_found(1, Duration::from_secs(3), |f| has_window(f, "Design Notes"))
            .is_some()
    );
    assert_eq!(harness.provider.searches.load(Ordering::SeqCst), 1);

    harness.send(SearchMsg::PanelHidden);
    harness.query(2, "design");
    let found = harness.wait_found(2, Duration::from_secs(3), |f| has_window(f, "Design Notes"));
    assert!(
        found.is_some(),
        "re-asking the same query after a hide must be served by a fresh search"
    );
    assert_eq!(
        harness.provider.searches.load(Ordering::SeqCst),
        2,
        "hide must drop the cached rows instead of recomposing from them"
    );
}
