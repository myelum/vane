//! Revision-aware plumbing between the search workers and the coordinator.
//!
//! [`LatestSlot`] hands the newest unstarted job to a worker; [`BatchQueue`] is the bounded
//! inbox that drops stale revisions and never blocks the workers sending into it.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use vane_core::query::Revision;

use super::{DEFAULT_QUEUE_CAPACITY, SearchBatch, SearchUpdate};

struct SlotInner<T> {
    pending: Option<T>,
    shutdown: bool,
}

/// Capacity-1 latest-wins slot replacing any unstarted job whenever a newer revision arrives.
pub(super) struct LatestSlot<T> {
    inner: Mutex<SlotInner<T>>,
    ready: Condvar,
}

impl<T> LatestSlot<T> {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                pending: None,
                shutdown: false,
            }),
            ready: Condvar::new(),
        }
    }

    pub(super) fn replace(&self, job: T) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.pending = Some(job);
        self.ready.notify_one();
    }

    pub(super) fn take_blocking(&self) -> Option<T> {
        let mut guard = lock_unpoisoned(&self.inner);
        loop {
            if let Some(job) = guard.pending.take() {
                return Some(job);
            }
            if guard.shutdown {
                return None;
            }
            guard = wait_unpoisoned(&self.ready, guard);
        }
    }

    pub(super) fn shutdown(&self) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.shutdown = true;
        guard.pending = None;
        self.ready.notify_all();
    }
}

struct QueueInner {
    patches: VecDeque<SearchBatch>,
    pending_answer: Option<SearchBatch>,
    pending_provider_done: Option<Revision>,
    highest_revision: Revision,
    closed: bool,
}

impl QueueInner {
    fn reset_for_revision(&mut self, revision: Revision) {
        self.highest_revision = revision;
        self.patches.clear();
        self.pending_answer = None;
        self.pending_provider_done = None;
    }

    fn pop_next(&mut self) -> Option<SearchBatch> {
        if let Some(batch) = self.patches.pop_front() {
            return Some(batch);
        }
        if let Some(answer) = self.pending_answer.take() {
            return Some(answer);
        }
        self.pending_provider_done
            .take()
            .map(|revision| SearchBatch {
                revision,
                update: SearchUpdate::ProviderDone,
            })
    }
}

/// Bounded latest-revision inbox that drops stale revisions and never blocks senders.
///
/// Patch bursts evict the oldest unread patch once full, while calculator answers and
/// provider-completion markers occupy dedicated O(1) slots so overflow never stalls settling.
pub(super) struct BatchQueue {
    inner: Mutex<QueueInner>,
    ready: Condvar,
    capacity: usize,
}

impl BatchQueue {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                patches: VecDeque::with_capacity(capacity.min(DEFAULT_QUEUE_CAPACITY)),
                pending_answer: None,
                pending_provider_done: None,
                highest_revision: Revision(0),
                closed: false,
            }),
            ready: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    pub(super) fn advance_revision(&self, revision: Revision) {
        let mut guard = lock_unpoisoned(&self.inner);
        if revision > guard.highest_revision {
            guard.reset_for_revision(revision);
        }
    }

    pub(super) fn push(&self, batch: SearchBatch) {
        let mut guard = lock_unpoisoned(&self.inner);
        if guard.closed || batch.revision < guard.highest_revision {
            return;
        }
        if batch.revision > guard.highest_revision {
            guard.reset_for_revision(batch.revision);
        }
        match batch.update {
            SearchUpdate::Patch(_) => {
                if guard.patches.len() >= self.capacity {
                    let _ = guard.patches.pop_front();
                }
                guard.patches.push_back(batch);
            }
            SearchUpdate::Answer(_) => {
                guard.pending_answer = Some(batch);
            }
            SearchUpdate::ProviderDone => {
                guard.pending_provider_done = Some(batch.revision);
            }
        }
        self.ready.notify_one();
    }

    pub(super) fn try_drain(&self) -> Vec<SearchBatch> {
        let mut guard = lock_unpoisoned(&self.inner);
        let extra = usize::from(guard.pending_answer.is_some())
            + usize::from(guard.pending_provider_done.is_some());
        let mut drained = Vec::with_capacity(guard.patches.len() + extra);
        drained.extend(guard.patches.drain(..));
        if let Some(answer) = guard.pending_answer.take() {
            drained.push(answer);
        }
        if let Some(revision) = guard.pending_provider_done.take() {
            drained.push(SearchBatch {
                revision,
                update: SearchUpdate::ProviderDone,
            });
        }
        drained
    }

    pub(super) fn recv_timeout(&self, timeout: Duration) -> Option<SearchBatch> {
        let deadline = Instant::now() + timeout;
        let mut guard = lock_unpoisoned(&self.inner);
        loop {
            if let Some(batch) = guard.pop_next() {
                return Some(batch);
            }
            if guard.closed {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            guard = wait_timeout_unpoisoned(&self.ready, guard, remaining);
        }
    }

    pub(super) fn close(&self) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.closed = true;
        self.ready.notify_all();
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_unpoisoned<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

fn wait_timeout_unpoisoned<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    timeout: Duration,
) -> MutexGuard<'a, T> {
    condvar
        .wait_timeout(guard, timeout)
        .map_or_else(|poison| poison.into_inner().0, |(guard, _)| guard)
}
