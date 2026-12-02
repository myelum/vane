//! Installed application discovery, open-window snapshotting, and typed activation.
//!
//! Runs COM shell enumeration and top-level HWND snapshotting on dedicated background
//! workers so the UI and paint threads never touch COM or Win32 enumeration APIs.

pub mod apps;
pub mod launch;
pub mod windows;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vane_core::query::Intent;
use vane_core::rank::SOURCE_CAP;

use crate::search::{SearchPatch, SearchProvider};

pub use apps::{
    AppCatalog, AppDiscoveryBackend, AppEntry, AppSource, DEFAULT_APPS_LIMIT, MAX_DISCOVERED_APPS,
    MAX_START_MENU_DEPTH, RawApp, ShortcutResolver, SystemAppDiscovery, deduplicate_apps,
    scan_start_menu_dir, stable_identity,
};
pub use launch::{
    LaunchBackend, LaunchError, MAX_AUMID_LEN, SystemLaunchBackend, launch_app, launch_system_app,
    validate_aumid, validate_file_target,
};
pub use windows::{
    LiveWindowState, MAX_OPEN_WINDOWS, OpenWindow, SwitchError, SystemWindowBackend, WindowBackend,
    WindowCatalog, WindowIdentity, switch_window,
};

/// Background `SearchProvider` combining cached installed apps and open top-level windows.
///
/// Serves queries strictly from in-memory snapshots maintained by the dedicated catalog
/// workers so search never blocks on COM enumeration or UI-thread Win32 calls.
pub struct CatalogProvider {
    apps: Arc<AppCatalog>,
    windows: Arc<WindowCatalog>,
}

impl CatalogProvider {
    /// Wrap an [`AppCatalog`] and [`WindowCatalog`] into a combined search provider.
    #[must_use]
    pub fn new(apps: Arc<AppCatalog>, windows: Arc<WindowCatalog>) -> Self {
        Self { apps, windows }
    }

    /// Borrow the underlying installed-apps catalog.
    #[must_use]
    pub fn apps(&self) -> &Arc<AppCatalog> {
        &self.apps
    }

    /// Borrow the underlying open-windows catalog.
    #[must_use]
    pub fn windows(&self) -> &Arc<WindowCatalog> {
        &self.windows
    }
}

impl SearchProvider for CatalogProvider {
    fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Intent::Find { term, .. } = intent else {
            return;
        };
        let apps = self.apps.find(term, SOURCE_CAP);
        if cancel.load(Ordering::Acquire) {
            return;
        }
        emit(SearchPatch::Apps(apps));

        let open_windows = self.windows.find(term, SOURCE_CAP);
        if cancel.load(Ordering::Acquire) {
            return;
        }
        emit(SearchPatch::Windows(open_windows));
    }

    fn on_summon(&self) {
        self.windows.request_refresh();
    }
}

/// Callback fired on the worker thread after each published snapshot, outside the state lock.
pub(crate) type PublishListener = Arc<dyn Fn() + Send + Sync>;

struct SnapshotState<T> {
    entries: Arc<[T]>,
    generation: u64,
    refresh_requested: bool,
    shutdown: bool,
    on_publish: Option<PublishListener>,
}

/// Shared background snapshot cache executed on a dedicated owned worker thread.
pub(crate) struct BackgroundSnapshot<T: Send + Sync + 'static> {
    state: Arc<Mutex<SnapshotState<T>>>,
    notify: Arc<Condvar>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Send + Sync + 'static> BackgroundSnapshot<T> {
    /// Spawn a named background worker that refreshes `entries` whenever signaled.
    pub(crate) fn spawn(
        thread_name: &str,
        refresh: impl Fn() -> Vec<T> + Send + 'static,
    ) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(SnapshotState {
            entries: Arc::from([]),
            generation: 0,
            refresh_requested: false,
            shutdown: false,
            on_publish: None,
        }));
        let notify = Arc::new(Condvar::new());
        let worker_state = Arc::clone(&state);
        let worker_notify = Arc::clone(&notify);
        let worker = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || run_snapshot_worker(&refresh, &worker_state, &worker_notify))?;
        Ok(Self {
            state,
            notify,
            worker: Some(worker),
        })
    }

    /// Register the callback fired after every published snapshot (replaces any previous one).
    pub(crate) fn set_publish_listener(&self, listener: PublishListener) {
        lock_unpoisoned(&self.state).on_publish = Some(listener);
    }

    /// Signal the background worker to refresh without blocking the caller.
    pub(crate) fn request_refresh(&self) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.refresh_requested = true;
        self.notify.notify_all();
    }

    /// Signal a refresh and wait up to `timeout` for the next generation to publish.
    pub(crate) fn refresh_blocking(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = lock_unpoisoned(&self.state);
        let target_gen = guard.generation.saturating_add(1);
        guard.refresh_requested = true;
        self.notify.notify_all();

        while guard.generation < target_gen && !guard.shutdown {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            guard = wait_timeout_unpoisoned(&self.notify, guard, remaining);
        }
        guard.generation >= target_gen
    }

    /// Clone the latest published snapshot handle in O(1) time.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Arc<[T]> {
        let guard = lock_unpoisoned(&self.state);
        Arc::clone(&guard.entries)
    }
}

impl<T: Send + Sync + 'static> Drop for BackgroundSnapshot<T> {
    fn drop(&mut self) {
        {
            let mut guard = lock_unpoisoned(&self.state);
            guard.shutdown = true;
            self.notify.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn run_snapshot_worker<T>(
    refresh: &dyn Fn() -> Vec<T>,
    state: &Mutex<SnapshotState<T>>,
    cv: &Condvar,
) {
    loop {
        {
            let mut guard = lock_unpoisoned(state);
            while !guard.refresh_requested && !guard.shutdown {
                guard = wait_unpoisoned(cv, guard);
            }
            if guard.shutdown {
                return;
            }
            guard.refresh_requested = false;
        }
        let next_entries = refresh();
        let mut guard = lock_unpoisoned(state);
        if guard.shutdown {
            return;
        }
        guard.entries = Arc::from(next_entries);
        guard.generation = guard.generation.saturating_add(1);
        let listener = guard.on_publish.clone();
        cv.notify_all();
        drop(guard);
        if let Some(listener) = listener {
            listener();
        }
    }
}

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_unpoisoned<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

fn wait_timeout_unpoisoned<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    timeout: Duration,
) -> std::sync::MutexGuard<'a, T> {
    cv.wait_timeout(guard, timeout)
        .map_or_else(|poison| poison.into_inner().0, |(guard, _)| guard)
}

/// RAII guard for Win32 COM STA initialization on worker or launch threads.
#[cfg(windows)]
pub(crate) struct ComGuard {
    should_uninit: bool,
}

#[cfg(windows)]
impl ComGuard {
    /// Initialize COM as an STA apartment on the current thread.
    ///
    /// Tolerates `RPC_E_CHANGED_MODE` without uninitializing on drop, and uninitializes on
    /// drop whenever this call incremented the COM initialization count (`S_OK` or `S_FALSE`).
    pub(crate) fn init_sta() -> Result<Self, ::windows::core::HRESULT> {
        use ::windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use ::windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
        };

        // SAFETY: Passing `None` for the reserved pointer and documented `COINIT` flags
        // initializes COM for the calling thread without mutating shared Rust state.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(hr)
        }
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1:1 with the successful `CoInitializeEx` call on this thread.
            unsafe {
                ::windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}
