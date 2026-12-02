//! One-shot working-set trimming for the hidden resident launcher.
//!
//! A single worker thread sleeps on a condvar with no timeout while nothing is scheduled, so an
//! idle launcher takes zero wakeups from it. [`WorkingSetTrimmer::schedule`] arms one delayed
//! trim, repeated calls coalesce into the latest deadline, and [`WorkingSetTrimmer::cancel`]
//! disarms it (a summon must never race a trim that would re-fault the warm panel pages).

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Delay after a hide before the working set is trimmed (long enough to skip rapid re-summons).
pub const TRIM_AFTER_HIDE: Duration = Duration::from_secs(2);

/// Delay after the resident window is ready before the one-shot startup trim.
pub const TRIM_AFTER_READY: Duration = Duration::from_secs(5);

struct TrimState {
    due: Option<Instant>,
    shutdown: bool,
}

struct Shared {
    state: Mutex<TrimState>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, TrimState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Owns the trim worker thread; dropping it joins the thread without running a pending trim.
pub struct WorkingSetTrimmer {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl WorkingSetTrimmer {
    /// Start the parked worker that runs `action` each time a scheduled trim becomes due.
    pub fn spawn(action: impl Fn() + Send + 'static) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(TrimState {
                due: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("vane-trim".to_owned())
            .spawn(move || run_worker(&worker_shared, &action))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Arm one trim `delay` from now, replacing any pending deadline (coalescing).
    pub fn schedule(&self, delay: Duration) {
        self.shared.lock().due = Some(Instant::now() + delay);
        self.shared.wake.notify_all();
    }

    /// Disarm a pending trim so it never runs.
    pub fn cancel(&self) {
        self.shared.lock().due = None;
        self.shared.wake.notify_all();
    }
}

impl Drop for WorkingSetTrimmer {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.shutdown = true;
            state.due = None;
        }
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Park until a deadline passes, run `action` once, then park again; exit on shutdown.
fn run_worker(shared: &Shared, action: &dyn Fn()) {
    loop {
        let mut state = shared.lock();
        loop {
            if state.shutdown {
                return;
            }
            let Some(due) = state.due else {
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let now = Instant::now();
            if now >= due {
                state.due = None;
                break;
            }
            state = shared
                .wake
                .wait_timeout(state, due - now)
                .map_or_else(|poison| poison.into_inner().0, |(guard, _)| guard);
        }
        drop(state);
        action();
    }
}

/// Ask Windows to move every page of this process out of its working set (soft page-out).
///
/// Pages stay in the standby list, so a later summon soft-faults them back instead of reading
/// from disk. Does nothing on other platforms.
#[cfg(windows)]
pub fn trim_process_working_set() {
    use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for this process, and the
    // `usize::MAX` pair is the documented request to trim as many pages as possible; no
    // Rust-owned memory is read or written through the call.
    let trimmed =
        unsafe { SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0) };
    if trimmed == 0 {
        tracing::debug!("working-set trim was refused by the operating system");
    }
}

/// Working-set trimming is a Windows-only memory policy; this platform keeps its pages.
#[cfg(not(windows))]
pub fn trim_process_working_set() {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::WorkingSetTrimmer;

    fn counting() -> (Arc<AtomicUsize>, impl Fn() + Send + 'static) {
        let count = Arc::new(AtomicUsize::new(0));
        let action_count = Arc::clone(&count);
        (count, move || {
            action_count.fetch_add(1, Ordering::SeqCst);
        })
    }

    fn wait_for(count: &AtomicUsize, expected: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if count.load(Ordering::SeqCst) >= expected {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        count.load(Ordering::SeqCst) >= expected
    }

    #[test]
    fn never_trims_without_a_schedule() {
        let (count, action) = counting();
        let _trimmer = WorkingSetTrimmer::spawn(action).expect("spawn");
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "idle trimmer must not fire"
        );
    }

    #[test]
    fn scheduled_trim_fires_once_after_its_delay() {
        let (count, action) = counting();
        let trimmer = WorkingSetTrimmer::spawn(action).expect("spawn");
        let armed = Instant::now();
        trimmer.schedule(Duration::from_millis(60));
        assert!(
            wait_for(&count, 1, Duration::from_secs(2)),
            "trim must fire"
        );
        assert!(
            armed.elapsed() >= Duration::from_millis(60),
            "not before the delay"
        );
        thread::sleep(Duration::from_millis(150));
        assert_eq!(count.load(Ordering::SeqCst), 1, "one-shot, never polling");
    }

    #[test]
    fn cancel_prevents_a_pending_trim() {
        let (count, action) = counting();
        let trimmer = WorkingSetTrimmer::spawn(action).expect("spawn");
        trimmer.schedule(Duration::from_millis(80));
        trimmer.cancel();
        thread::sleep(Duration::from_millis(250));
        assert_eq!(count.load(Ordering::SeqCst), 0, "summon cancels the trim");
    }

    #[test]
    fn repeated_schedules_coalesce_into_one_trim() {
        let (count, action) = counting();
        let trimmer = WorkingSetTrimmer::spawn(action).expect("spawn");
        for _ in 0..8 {
            trimmer.schedule(Duration::from_millis(60));
        }
        assert!(wait_for(&count, 1, Duration::from_secs(2)));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(count.load(Ordering::SeqCst), 1, "coalesced");
    }

    #[test]
    fn dropping_the_trimmer_discards_a_pending_trim_and_joins() {
        let (count, action) = counting();
        let trimmer = WorkingSetTrimmer::spawn(action).expect("spawn");
        trimmer.schedule(Duration::from_secs(30));
        let dropped = Instant::now();
        drop(trimmer);
        assert!(
            dropped.elapsed() < Duration::from_secs(2),
            "drop must not wait for the deadline"
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
}
