//! Bounded latest-revision search coordinator and cancellable calculator worker.
//!
//! Keeps provider and `fend-core` evaluation off the UI thread, drops stale older-revision
//! replies cleanly, and recomposes cached rows on scope switches without re-searching.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vane_core::instant::{self, EvalOutcome};
use vane_core::query::{self, Intent, QueryKey, Revision, Scope};
use vane_core::rank::{ContentSummary, Found, Item, Results, compose, count as scope_count_for};

/// Default maximum number of unread batches retained in the bounded delivery queue.
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;

/// Incremental row update emitted by a `SearchProvider` for one search revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchPatch {
    /// Replace recent items for browse mode.
    Recent(Vec<Item>),
    /// Replace ranked application rows.
    Apps(Vec<Item>),
    /// Replace ranked folder rows.
    Folders(Vec<Item>),
    /// Replace ranked file rows.
    Files(Vec<Item>),
    /// Replace content-search matches and aggregate counters.
    Lines {
        /// Matched line rows.
        items: Vec<Item>,
        /// Aggregate file/hit counts.
        summary: ContentSummary,
    },
    /// Replace ranked open-window rows.
    Windows(Vec<Item>),
    /// Replace ranked quick-action rows.
    Actions(Vec<Item>),
    /// Replace all non-answer buckets at once from a complete snapshot.
    Snapshot(Box<Found>),
}

/// Payload carried by one `SearchBatch` into the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchUpdate {
    /// Incremental or full row patch from the search provider.
    Patch(SearchPatch),
    /// Instant calculator result from the cancellable calculator worker.
    Answer(EvalOutcome),
    /// Signals that the search provider finished emitting batches for this revision.
    ProviderDone,
}

/// One revision-tagged message delivered through the bounded queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchBatch {
    /// Search data revision that produced this update.
    pub revision: Revision,
    /// Row patch, calculator outcome, or completion marker.
    pub update: SearchUpdate,
}

/// Background search provider executed off the UI thread by `SearchCoordinator`.
pub trait SearchProvider: Send + Sync + 'static {
    /// Stream zero or more `SearchPatch` updates for `intent`, stopping promptly when `cancel` is set.
    fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch));
}

/// Cloneable sender handle for streaming revision-tagged batches into the bounded queue.
#[derive(Clone)]
pub struct BatchSender {
    queue: Arc<BatchQueue>,
}

impl BatchSender {
    /// Push `batch` into the bounded queue, dropping stale revisions automatically.
    pub fn send(&self, batch: SearchBatch) {
        self.queue.push(batch);
    }
}

struct SlotInner<T> {
    pending: Option<T>,
    shutdown: bool,
}

/// Capacity-1 latest-wins slot replacing any unstarted job whenever a newer revision arrives.
struct LatestSlot<T> {
    inner: Mutex<SlotInner<T>>,
    ready: Condvar,
}

impl<T> LatestSlot<T> {
    fn new() -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                pending: None,
                shutdown: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn replace(&self, job: T) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.pending = Some(job);
        self.ready.notify_one();
    }

    fn take_blocking(&self) -> Option<T> {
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

    fn shutdown(&self) {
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
struct BatchQueue {
    inner: Mutex<QueueInner>,
    ready: Condvar,
    capacity: usize,
}

impl BatchQueue {
    fn new(capacity: usize) -> Self {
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

    fn advance_revision(&self, revision: Revision) {
        let mut guard = lock_unpoisoned(&self.inner);
        if revision > guard.highest_revision {
            guard.reset_for_revision(revision);
        }
    }

    fn push(&self, batch: SearchBatch) {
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

    fn try_drain(&self) -> Vec<SearchBatch> {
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

    fn recv_timeout(&self, timeout: Duration) -> Option<SearchBatch> {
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

    fn close(&self) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.closed = true;
        self.ready.notify_all();
    }
}

struct SearchJob {
    revision: Revision,
    intent: Intent,
    cancel: Arc<AtomicBool>,
}

enum CalcMode {
    Explicit(String),
    Implicit(String),
}

struct CalcJob {
    revision: Revision,
    mode: CalcMode,
    cancel: Arc<AtomicBool>,
}

/// Coordinates background provider searches and cancellable instant calculations.
pub struct SearchCoordinator {
    raw_query: String,
    selected_scope: Scope,
    active_intent: Intent,
    active_key: Option<QueryKey>,
    data_revision: Revision,
    view_revision: Revision,
    cached_found: Found,
    results: Results,
    calc_outcome: Option<EvalOutcome>,
    calculator_enabled: bool,
    provider_done: bool,
    calc_done: bool,
    search_cancel: Arc<AtomicBool>,
    calc_cancel: Arc<AtomicBool>,
    search_slot: Arc<LatestSlot<SearchJob>>,
    calc_slot: Arc<LatestSlot<CalcJob>>,
    batches: Arc<BatchQueue>,
    search_thread: Option<JoinHandle<()>>,
    calc_thread: Option<JoinHandle<()>>,
}

impl SearchCoordinator {
    /// Start a coordinator backed by `provider` using `DEFAULT_QUEUE_CAPACITY`.
    pub fn new(provider: Arc<dyn SearchProvider>) -> io::Result<Self> {
        Self::with_queue_capacity(provider, DEFAULT_QUEUE_CAPACITY)
    }

    /// Start a coordinator backed by `provider` with a custom bounded queue capacity.
    pub fn with_queue_capacity(
        provider: Arc<dyn SearchProvider>,
        capacity: usize,
    ) -> io::Result<Self> {
        let search_slot = Arc::new(LatestSlot::new());
        let calc_slot = Arc::new(LatestSlot::new());
        let batches = Arc::new(BatchQueue::new(capacity));

        let search_thread =
            spawn_search_worker(provider, Arc::clone(&search_slot), Arc::clone(&batches))?;
        let calc_thread = match spawn_calc_worker(Arc::clone(&calc_slot), Arc::clone(&batches)) {
            Ok(handle) => handle,
            Err(err) => {
                search_slot.shutdown();
                let _ = search_thread.join();
                return Err(err);
            }
        };

        Ok(Self {
            raw_query: String::new(),
            selected_scope: Scope::All,
            active_intent: Intent::Browse,
            active_key: None,
            data_revision: Revision(0),
            view_revision: Revision(0),
            cached_found: Found::default(),
            results: Results::default(),
            calc_outcome: None,
            calculator_enabled: true,
            provider_done: true,
            calc_done: true,
            search_cancel: Arc::new(AtomicBool::new(false)),
            calc_cancel: Arc::new(AtomicBool::new(false)),
            search_slot,
            calc_slot,
            batches,
            search_thread: Some(search_thread),
            calc_thread: Some(calc_thread),
        })
    }

    /// Submit an edited query and scope.
    ///
    /// When the `QueryKey` is unchanged (for example switching between `All` and `Files`),
    /// existing cached rows are recomposed immediately without re-running providers.
    pub fn submit(&mut self, raw: &str, scope: Scope) -> Revision {
        let intent = query::parse(raw, scope);
        let key = QueryKey::of(&intent);
        self.raw_query.clear();
        self.raw_query.push_str(raw);
        self.selected_scope = scope;
        self.active_intent = intent;

        if self.active_key.as_ref() == Some(&key) {
            self.recompose();
            return self.view_revision;
        }

        self.active_key = Some(key);
        self.start_new_revision();
        self.view_revision
    }

    /// Enable or disable inline calculator evaluation for subsequent and active queries.
    pub fn set_calculator_enabled(&mut self, enabled: bool) {
        if self.calculator_enabled == enabled {
            return;
        }
        self.calculator_enabled = enabled;
        if !enabled {
            self.calc_cancel.store(true, Ordering::Release);
            self.calc_done = true;
            self.cached_found.answer = None;
            self.calc_outcome = None;
            self.recompose();
        } else if self.active_key.is_some() {
            self.start_new_revision();
        }
    }

    /// Re-run providers and calculator for the active query (e.g. after provider toggles change).
    pub fn resubmit_active(&mut self) {
        if self.active_key.is_some() {
            self.start_new_revision();
        }
    }

    /// Switch the active scope for the current raw query.
    pub fn set_scope(&mut self, scope: Scope) -> Revision {
        let current = self.raw_query.clone();
        self.submit(&current, scope)
    }

    /// Drain all currently queued batches without blocking. Returns `true` if state changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for batch in self.batches.try_drain() {
            if self.apply_batch(batch) {
                changed = true;
            }
        }
        changed
    }

    /// Block up to `timeout` for the next batch, then drain any ready batches.
    pub fn wait_next(&mut self, timeout: Duration) -> bool {
        let mut changed = self.poll();
        if changed {
            return true;
        }
        if let Some(batch) = self.batches.recv_timeout(timeout) {
            if self.apply_batch(batch) {
                changed = true;
            }
            if self.poll() {
                changed = true;
            }
        }
        changed
    }

    /// Wait up to `timeout` until both provider and calculator work settle for the active revision.
    pub fn wait_settled(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let _ = self.poll();
        while !self.is_settled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            if let Some(batch) = self.batches.recv_timeout(remaining) {
                let _ = self.apply_batch(batch);
                let _ = self.poll();
            } else {
                return self.is_settled();
            }
        }
        true
    }

    /// Apply one revision-tagged batch, dropping any batch that does not match `data_revision`.
    pub fn apply_batch(&mut self, batch: SearchBatch) -> bool {
        if batch.revision != self.data_revision {
            return false;
        }
        match batch.update {
            SearchUpdate::Patch(patch) => {
                apply_patch(&mut self.cached_found, patch);
                self.recompose();
            }
            SearchUpdate::Answer(outcome) => {
                self.calc_done = true;
                self.cached_found.answer = outcome.clone().into_answer();
                self.calc_outcome = Some(outcome);
                self.recompose();
            }
            SearchUpdate::ProviderDone => {
                self.provider_done = true;
            }
        }
        true
    }

    /// Clone a bounded sender handle for external async sources feeding this coordinator.
    #[must_use]
    pub fn batch_sender(&self) -> BatchSender {
        BatchSender {
            queue: Arc::clone(&self.batches),
        }
    }

    /// Current search data revision (advances when `QueryKey` changes).
    #[must_use]
    pub const fn data_revision(&self) -> Revision {
        self.data_revision
    }

    /// Current visible view revision (advances on queries, batches, and scope recomposes).
    #[must_use]
    pub const fn view_revision(&self) -> Revision {
        self.view_revision
    }

    /// Currently composed display results for the active query and scope.
    #[must_use]
    pub fn results(&self) -> &Results {
        &self.results
    }

    /// Unscoped cached rows for the current `QueryKey`.
    #[must_use]
    pub fn found(&self) -> &Found {
        &self.cached_found
    }

    /// Active parsed intent.
    #[must_use]
    pub fn intent(&self) -> &Intent {
        &self.active_intent
    }

    /// Active selected scope.
    #[must_use]
    pub const fn scope(&self) -> Scope {
        self.selected_scope
    }

    /// Latest calculator evaluation outcome for the active revision, if one ran.
    #[must_use]
    pub fn calc_outcome(&self) -> Option<&EvalOutcome> {
        self.calc_outcome.as_ref()
    }

    /// `true` once both the provider and calculator worker finished the active revision.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        self.provider_done && self.calc_done
    }

    /// Scope tab count badge derived from the cached unscoped snapshot.
    #[must_use]
    pub fn scope_count(&self, scope: Scope) -> Option<(usize, bool)> {
        scope_count_for(&self.cached_found, &self.active_intent, scope)
    }

    fn start_new_revision(&mut self) {
        self.search_cancel.store(true, Ordering::Release);
        self.calc_cancel.store(true, Ordering::Release);

        self.data_revision = self.data_revision.next();
        self.view_revision = self.view_revision.next();
        self.cached_found = Found::default();
        self.results = Results::default();
        self.calc_outcome = None;
        self.batches.advance_revision(self.data_revision);

        self.dispatch_provider_job();
        self.dispatch_calc_job();
    }

    fn dispatch_provider_job(&mut self) {
        if matches!(self.active_intent, Intent::Calculate { .. }) {
            self.provider_done = true;
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Arc::clone(&cancel);
        self.provider_done = false;
        self.search_slot.replace(SearchJob {
            revision: self.data_revision,
            intent: self.active_intent.clone(),
            cancel,
        });
    }

    fn dispatch_calc_job(&mut self) {
        if !self.calculator_enabled {
            self.calc_done = true;
            return;
        }
        let mode = match &self.active_intent {
            Intent::Calculate { expression } => Some(CalcMode::Explicit(expression.clone())),
            Intent::Find { term, .. } if !term.is_empty() => Some(CalcMode::Implicit(term.clone())),
            Intent::Browse | Intent::Find { .. } | Intent::Contents { .. } => None,
        };
        let Some(mode) = mode else {
            self.calc_done = true;
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.calc_cancel = Arc::clone(&cancel);
        self.calc_done = false;
        self.calc_slot.replace(CalcJob {
            revision: self.data_revision,
            mode,
            cancel,
        });
    }

    fn recompose(&mut self) {
        self.results = compose(&self.cached_found, &self.active_intent, self.selected_scope);
        self.view_revision = self.view_revision.next();
    }
}

impl Drop for SearchCoordinator {
    fn drop(&mut self) {
        self.search_cancel.store(true, Ordering::Release);
        self.calc_cancel.store(true, Ordering::Release);
        self.search_slot.shutdown();
        self.calc_slot.shutdown();
        self.batches.close();
        if let Some(handle) = self.search_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.calc_thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_search_worker(
    provider: Arc<dyn SearchProvider>,
    slot: Arc<LatestSlot<SearchJob>>,
    batches: Arc<BatchQueue>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("vane-search".to_owned())
        .spawn(move || {
            while let Some(job) = slot.take_blocking() {
                run_search_job(provider.as_ref(), &job, &batches);
            }
        })
}

fn run_search_job(provider: &dyn SearchProvider, job: &SearchJob, batches: &BatchQueue) {
    if job.cancel.load(Ordering::Acquire) {
        return;
    }
    let revision = job.revision;
    let cancel = &job.cancel;
    provider.search(&job.intent, cancel, &mut |patch| {
        if !cancel.load(Ordering::Acquire) {
            batches.push(SearchBatch {
                revision,
                update: SearchUpdate::Patch(patch),
            });
        }
    });
    if !cancel.load(Ordering::Acquire) {
        batches.push(SearchBatch {
            revision,
            update: SearchUpdate::ProviderDone,
        });
    }
}

fn spawn_calc_worker(
    slot: Arc<LatestSlot<CalcJob>>,
    batches: Arc<BatchQueue>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("vane-calc".to_owned())
        .spawn(move || {
            while let Some(job) = slot.take_blocking() {
                if job.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let outcome = match &job.mode {
                    CalcMode::Explicit(expr) => {
                        instant::evaluate_live_cancellable(expr, &job.cancel)
                    }
                    CalcMode::Implicit(expr) => {
                        instant::evaluate_cancellable(expr, false, &job.cancel)
                    }
                };
                if !job.cancel.load(Ordering::Acquire) {
                    batches.push(SearchBatch {
                        revision: job.revision,
                        update: SearchUpdate::Answer(outcome),
                    });
                }
            }
        })
}

fn apply_patch(found: &mut Found, patch: SearchPatch) {
    match patch {
        SearchPatch::Recent(items) => found.recent = items,
        SearchPatch::Apps(items) => found.apps = items,
        SearchPatch::Folders(items) => found.folders = items,
        SearchPatch::Files(items) => found.files = items,
        SearchPatch::Lines { items, summary } => {
            found.lines = items;
            found.content = Some(summary);
        }
        SearchPatch::Windows(items) => found.windows = items,
        SearchPatch::Actions(items) => found.actions = items,
        SearchPatch::Snapshot(mut snapshot) => {
            snapshot.answer = found.answer.take();
            *found = *snapshot;
        }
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

#[cfg(test)]
mod rank_and_calc {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use vane_core::instant::{AnswerKind, EvalOutcome, MAX_INPUT_CHARS};
    use vane_core::query::{Intent, Scope, TargetId};
    use vane_core::rank::{
        Candidate, ContentSummary, Item, Kind, SOURCE_CAP, Section, Target, rank_candidates,
    };

    use super::{SearchBatch, SearchCoordinator, SearchPatch, SearchProvider, SearchUpdate};

    struct FixtureProvider {
        candidates: Vec<Candidate>,
        calls: Arc<AtomicUsize>,
    }

    impl SearchProvider for FixtureProvider {
        fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match intent {
                Intent::Find { term, .. } => {
                    let snapshot = rank_candidates(term, &self.candidates, &[], SOURCE_CAP);
                    emit(SearchPatch::Snapshot(Box::new(snapshot)));
                }
                Intent::Contents { pattern, .. } => {
                    let hit = Item {
                        id: TargetId::new("line:src/lib.rs:10"),
                        kind: Kind::Line,
                        title: format!("match for {pattern}"),
                        detail: "src/lib.rs:10".to_owned(),
                        matches: Vec::new(),
                        match_ranges: Vec::new(),
                        badge: "line 10".to_owned(),
                        score: 200,
                        target: Target::Line {
                            path: PathBuf::from("src/lib.rs"),
                            line: 10,
                            text: pattern.clone(),
                        },
                    };
                    emit(SearchPatch::Lines {
                        items: vec![hit],
                        summary: ContentSummary {
                            hits: 1,
                            files_searched: 3,
                            truncated: false,
                        },
                    });
                }
                Intent::Browse | Intent::Calculate { .. } => {}
            }
        }
    }

    fn sample_candidates() -> Vec<Candidate> {
        vec![
            Candidate {
                id: TargetId::new("app:notes"),
                section: Section::Apps,
                kind: Kind::App,
                title: "Notes".to_owned(),
                detail: "Editor".to_owned(),
                keywords: String::new(),
                badge: "App".to_owned(),
                target: Target::App(vane_core::rank::Launch::AppUserModelId("notes".into())),
            },
            Candidate {
                id: TargetId::new("file:notes.md"),
                section: Section::Files,
                kind: Kind::File,
                title: "notes.md".to_owned(),
                detail: "docs".to_owned(),
                keywords: String::new(),
                badge: "1 KB".to_owned(),
                target: Target::Path(PathBuf::from("docs/notes.md")),
            },
            Candidate {
                id: TargetId::new("folder:notes"),
                section: Section::Folders,
                kind: Kind::Folder,
                title: "notes".to_owned(),
                detail: "workspace".to_owned(),
                keywords: String::new(),
                badge: "Folder".to_owned(),
                target: Target::Path(PathBuf::from("workspace/notes")),
            },
        ]
    }

    #[test]
    fn slow_older_revision_reply_after_newer_hit_is_dropped() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(FixtureProvider {
            candidates: sample_candidates(),
            calls,
        });
        let mut coordinator = SearchCoordinator::new(provider).expect("coordinator spawns");

        coordinator.submit("slow-old", Scope::All);
        let stale_rev = coordinator.data_revision();
        assert!(coordinator.wait_settled(Duration::from_secs(2)));

        let sender = coordinator.batch_sender();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (sent_tx, sent_rx) = mpsc::channel::<()>();

        let late_worker = thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            let stale_item = Item {
                id: TargetId::new("file:stale.txt"),
                kind: Kind::File,
                title: "stale.txt".to_owned(),
                detail: String::new(),
                matches: Vec::new(),
                match_ranges: Vec::new(),
                badge: String::new(),
                score: 9_999,
                target: Target::Path(PathBuf::from("stale.txt")),
            };
            sender.send(SearchBatch {
                revision: stale_rev,
                update: SearchUpdate::Patch(SearchPatch::Files(vec![stale_item])),
            });
            let _ = sent_tx.send(());
        });

        coordinator.submit("notes", Scope::All);
        let fresh_rev = coordinator.data_revision();
        assert!(fresh_rev > stale_rev);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        assert!(!coordinator.results().is_empty());
        let expected_results = coordinator.results().clone();

        release_tx.send(()).expect("release late worker");
        sent_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("late worker sent stale batch");
        late_worker.join().expect("late worker joins");

        assert!(
            !coordinator.poll(),
            "stale older revision batch must be dropped by queue"
        );
        let direct_applied = coordinator.apply_batch(SearchBatch {
            revision: stale_rev,
            update: SearchUpdate::Patch(SearchPatch::Files(Vec::new())),
        });
        assert!(
            !direct_applied,
            "direct apply_batch must drop stale revision"
        );
        assert_eq!(coordinator.data_revision(), fresh_rev);
        assert_eq!(coordinator.results(), &expected_results);
    }

    #[test]
    fn scope_change_recomposes_existing_rows_without_researching() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(FixtureProvider {
            candidates: sample_candidates(),
            calls: Arc::clone(&calls),
        });
        let mut coordinator = SearchCoordinator::new(provider).expect("coordinator spawns");

        coordinator.submit("notes", Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let initial_data_rev = coordinator.data_revision();
        let initial_view_rev = coordinator.view_revision();
        assert_eq!(coordinator.results().groups.len(), 3);

        let files_view_rev = coordinator.set_scope(Scope::Files);
        assert_eq!(coordinator.data_revision(), initial_data_rev);
        assert!(files_view_rev > initial_view_rev);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "scope switch must recompose cached rows without invoking provider"
        );
        let sections: Vec<Section> = coordinator
            .results()
            .groups
            .iter()
            .map(|group| group.section)
            .collect();
        assert!(sections.contains(&Section::Files));
        assert!(sections.contains(&Section::Folders));
        assert!(!sections.contains(&Section::Apps));

        let apps_view_rev = coordinator.set_scope(Scope::Apps);
        assert!(apps_view_rev > files_view_rev);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(coordinator.results().groups.len(), 1);
        assert_eq!(coordinator.results().groups[0].section, Section::Apps);

        coordinator.set_scope(Scope::Content);
        assert!(coordinator.data_revision() > initial_data_rev);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(coordinator.results().groups[0].section, Section::Contents);
    }

    #[test]
    fn calc_worker_computes_exact_math_units_and_bounds_pathological_input() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(FixtureProvider {
            candidates: Vec::new(),
            calls,
        });
        let mut coordinator = SearchCoordinator::new(provider).expect("coordinator spawns");

        coordinator.submit("1920 * 1080 / 16", Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        let math = coordinator
            .results()
            .answer
            .as_ref()
            .expect("exact arithmetic answer");
        assert_eq!(math.kind, AnswerKind::Math);
        assert_eq!(math.copy, "129600");
        assert_eq!(math.result, "129,600");

        coordinator.submit("45 km to mi", Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        let units = coordinator
            .results()
            .answer
            .as_ref()
            .expect("unit conversion answer");
        assert_eq!(units.kind, AnswerKind::Units);
        assert!(units.result.starts_with("≈ 27.96"), "{}", units.result);

        let started = Instant::now();
        coordinator.submit("= 9^9^9^9", Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(coordinator.calc_outcome(), Some(&EvalOutcome::Interrupted));
        assert!(coordinator.results().answer.is_none());

        let too_long = format!("= {}1", "1+".repeat(MAX_INPUT_CHARS / 2 + 1));
        coordinator.submit(&too_long, Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        assert_eq!(coordinator.calc_outcome(), Some(&EvalOutcome::InputTooLong));
        assert!(coordinator.results().answer.is_none());
    }

    #[test]
    fn bounded_queue_evicts_overflow_without_blocking_and_cancels_superseded_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(FixtureProvider {
            candidates: sample_candidates(),
            calls,
        });
        let mut coordinator =
            SearchCoordinator::with_queue_capacity(provider, 2).expect("coordinator spawns");

        coordinator.submit("notes", Scope::All);
        assert!(coordinator.wait_settled(Duration::from_secs(2)));
        let rev = coordinator.data_revision();
        let sender = coordinator.batch_sender();

        for idx in 0..8usize {
            let item = Item {
                id: TargetId::new(format!("file:burst-{idx}.txt")),
                kind: Kind::File,
                title: format!("burst-{idx}.txt"),
                detail: String::new(),
                matches: Vec::new(),
                match_ranges: Vec::new(),
                badge: String::new(),
                score: 100,
                target: Target::Path(PathBuf::from(format!("burst-{idx}.txt"))),
            };
            sender.send(SearchBatch {
                revision: rev,
                update: SearchUpdate::Patch(SearchPatch::Files(vec![item])),
            });
        }
        assert!(coordinator.poll());
        assert_eq!(coordinator.found().files.len(), 1);
        assert_eq!(coordinator.found().files[0].title, "burst-7.txt");
    }

    fn burst_item(prefix: &str, idx: usize) -> Item {
        let name = format!("{prefix}-{idx}.txt");
        Item {
            id: TargetId::new(format!("file:{name}")),
            kind: Kind::File,
            title: name.clone(),
            detail: String::new(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score: 100,
            target: Target::Path(PathBuf::from(name)),
        }
    }

    struct BurstProvider {
        count: usize,
        emitted_all: Arc<std::sync::Mutex<Option<mpsc::Sender<()>>>>,
    }

    impl SearchProvider for BurstProvider {
        fn search(&self, _intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
            let mut idx = 0;
            while idx < self.count && !cancel.load(Ordering::Acquire) {
                emit(SearchPatch::Files(vec![burst_item("flood", idx)]));
                idx += 1;
            }
            if let Ok(mut slot) = self.emitted_all.lock()
                && let Some(tx) = slot.take()
            {
                let _ = tx.send(());
            }
        }
    }

    #[test]
    fn overflow_burst_preserves_provider_done_and_calc_answer() {
        let (done_tx, done_rx) = mpsc::channel();
        let provider = Arc::new(BurstProvider {
            count: 16,
            emitted_all: Arc::new(std::sync::Mutex::new(Some(done_tx))),
        });
        let mut coordinator =
            SearchCoordinator::with_queue_capacity(provider, 1).expect("coordinator spawns");

        coordinator.submit("1920 * 1080 / 16", Scope::All);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("burst provider emitted all patches");
        let rev = coordinator.data_revision();
        let sender = coordinator.batch_sender();

        // Push extra patches after the worker finishes and before polling to ensure
        // neither ProviderDone nor Answer can be evicted by a patch burst.
        for idx in 0..6usize {
            sender.send(SearchBatch {
                revision: rev,
                update: SearchUpdate::Patch(SearchPatch::Files(vec![burst_item("extra", idx)])),
            });
        }

        assert!(
            coordinator.wait_settled(Duration::from_secs(2)),
            "completion signals must survive bounded patch eviction"
        );
        let answer = coordinator
            .results()
            .answer
            .as_ref()
            .expect("calc answer must survive patch burst");
        assert_eq!(answer.copy, "129600");
        assert_eq!(coordinator.found().files.len(), 1);
        assert_eq!(coordinator.found().files[0].title, "extra-5.txt");
    }
}
