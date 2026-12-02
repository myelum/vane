//! Bounded asynchronous preview loader for Precision Split.
//!
//! Runs bounded text (`<= 16 KiB`), `rg:` line-context, folder, and item-metadata preview
//! loads on a dedicated background worker thread so the UI thread never performs synchronous
//! disk I/O. Drops stale revisions and releases buffered payloads immediately on hide or
//! selection change.

mod reader;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vane_core::query::{Revision, TargetId};
use vane_core::rank::Item;
use vane_ui::panel::{PreviewReply, PreviewRequest};

use crate::local::roots::{PlaceholderDetector, SystemPlaceholderDetector};

pub use reader::{
    PREVIEW_CONTEXT_BEFORE, PREVIEW_FOLDER_COUNTED, PREVIEW_FOLDER_SHOWN, PREVIEW_LINE_SCAN_BYTES,
    PREVIEW_MAX_LINE_CHARS, PREVIEW_MAX_LINES, PREVIEW_MAX_TEXT_BYTES, load_preview,
    load_preview_with_detector,
};

/// Non-blocking sink invoked by [`PreviewLoader`] when a fresh preview finishes loading.
pub type PreviewReplySink = Arc<dyn Fn(PreviewReply) + Send + Sync>;

struct PreviewJob {
    revision: Revision,
    item: Item,
    cancel: Arc<AtomicBool>,
}

struct JobSlotInner {
    pending: Option<PreviewJob>,
    shutdown: bool,
}

/// Capacity-1 latest-wins job slot; overwrites any unstarted job and drops it outside the lock.
struct LatestJobSlot {
    inner: Mutex<JobSlotInner>,
    ready: Condvar,
}

impl LatestJobSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(JobSlotInner {
                pending: None,
                shutdown: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn replace(&self, job: PreviewJob) {
        let displaced = {
            let mut guard = lock_unpoisoned(&self.inner);
            let old = guard.pending.replace(job);
            self.ready.notify_one();
            old
        };
        drop(displaced);
    }

    fn clear(&self) {
        let displaced = {
            let mut guard = lock_unpoisoned(&self.inner);
            guard.pending.take()
        };
        drop(displaced);
    }

    fn take_blocking(&self) -> Option<PreviewJob> {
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
        let displaced = {
            let mut guard = lock_unpoisoned(&self.inner);
            guard.shutdown = true;
            let old = guard.pending.take();
            self.ready.notify_all();
            old
        };
        drop(displaced);
    }
}

struct ReplySlotInner {
    latest: Option<PreviewReply>,
    min_revision: Revision,
    closed: bool,
}

/// Capacity-1 latest-revision reply slot releasing buffers immediately on clear or newer request.
struct ReplySlot {
    inner: Mutex<ReplySlotInner>,
    ready: Condvar,
}

impl ReplySlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(ReplySlotInner {
                latest: None,
                min_revision: Revision(0),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn invalidate(&self, revision: Revision) {
        let displaced = {
            let mut guard = lock_unpoisoned(&self.inner);
            if revision > guard.min_revision {
                guard.min_revision = revision;
            }
            guard.latest.take()
        };
        drop(displaced);
    }

    fn store_if_current(&self, reply: PreviewReply) -> bool {
        let (accepted, displaced) = {
            let mut guard = lock_unpoisoned(&self.inner);
            if guard.closed || reply.revision < guard.min_revision {
                (false, Some(reply))
            } else {
                let old = guard.latest.replace(reply);
                self.ready.notify_one();
                (true, old)
            }
        };
        drop(displaced);
        accepted
    }

    fn take(&self) -> Option<PreviewReply> {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.latest.take()
    }

    fn wait_take(&self, timeout: Duration) -> Option<PreviewReply> {
        let deadline = Instant::now() + timeout;
        let mut guard = lock_unpoisoned(&self.inner);
        loop {
            if let Some(reply) = guard.latest.take() {
                return Some(reply);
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

    fn has_buffered(&self) -> bool {
        lock_unpoisoned(&self.inner).latest.is_some()
    }

    fn close(&self) {
        let displaced = {
            let mut guard = lock_unpoisoned(&self.inner);
            guard.closed = true;
            let old = guard.latest.take();
            self.ready.notify_all();
            old
        };
        drop(displaced);
    }
}

/// Asynchronous bounded preview loader running disk I/O off the UI thread.
pub struct PreviewLoader {
    revision: Revision,
    active_target: Option<TargetId>,
    active_cancel: Arc<AtomicBool>,
    job_slot: Arc<LatestJobSlot>,
    reply_slot: Arc<ReplySlot>,
    worker: Option<JoinHandle<()>>,
}

impl PreviewLoader {
    /// Start a preview loader with the system cloud-placeholder detector and pull-based polling.
    pub fn new() -> io::Result<Self> {
        Self::with_options(Arc::new(SystemPlaceholderDetector), None)
    }

    /// Start a preview loader with a custom placeholder detector and optional push sink.
    pub fn with_options(
        detector: Arc<dyn PlaceholderDetector>,
        on_reply: Option<PreviewReplySink>,
    ) -> io::Result<Self> {
        let job_slot = Arc::new(LatestJobSlot::new());
        let reply_slot = Arc::new(ReplySlot::new());
        let worker = spawn_preview_worker(
            detector,
            Arc::clone(&job_slot),
            Arc::clone(&reply_slot),
            on_reply,
        )?;
        Ok(Self {
            revision: Revision(0),
            active_target: None,
            active_cancel: Arc::new(AtomicBool::new(false)),
            job_slot,
            reply_slot,
            worker: Some(worker),
        })
    }

    /// Enqueue an async preview load for `item`, cancelling any prior load and returning its revision.
    pub fn request(&mut self, item: &Item) -> Revision {
        let next = self.revision.next();
        self.request_for_revision(next, item);
        next
    }

    /// Enqueue an async preview load tagged with an explicit `revision` from `Panel`.
    pub fn request_for_revision(&mut self, revision: Revision, item: &Item) {
        self.active_cancel.store(true, Ordering::Release);
        self.revision = self.revision.max(revision);
        self.active_target = Some(item.id.clone());
        self.reply_slot.invalidate(self.revision);

        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::clone(&cancel);
        self.job_slot.replace(PreviewJob {
            revision: self.revision,
            item: item.clone(),
            cancel,
        });
    }

    /// Cancel any in-flight preview load and immediately drop all buffered preview data.
    pub fn cancel_and_clear(&mut self) {
        let next = self.revision.next();
        self.cancel_and_clear_to(next);
    }

    /// Cancel any in-flight preview load, advance to at least `revision`, and drop buffered data.
    pub fn cancel_and_clear_to(&mut self, revision: Revision) {
        self.active_cancel.store(true, Ordering::Release);
        self.revision = self.revision.max(revision);
        self.active_target = None;
        self.job_slot.clear();
        self.reply_slot.invalidate(self.revision);
    }

    /// Apply one [`PreviewRequest`] emitted by `Panel`.
    pub fn handle_request(&mut self, request: PreviewRequest) {
        match request {
            PreviewRequest::Load { revision, item } => self.request_for_revision(revision, &item),
            PreviewRequest::Clear { revision } => self.cancel_and_clear_to(revision),
        }
    }

    /// Take the latest ready reply without blocking, dropping any stale target/revision.
    pub fn poll(&mut self) -> Option<PreviewReply> {
        let reply = self.reply_slot.take()?;
        self.filter_current(reply)
    }

    /// Wait up to `timeout` for the latest reply matching the active `(revision, target_id)`.
    pub fn wait_next(&mut self, timeout: Duration) -> Option<PreviewReply> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let reply = self.reply_slot.wait_take(remaining)?;
            if let Some(current) = self.filter_current(reply) {
                return Some(current);
            }
        }
    }

    /// Active preview revision.
    #[must_use]
    pub const fn revision(&self) -> Revision {
        self.revision
    }

    /// `true` when an unread reply buffer is currently held by the loader.
    #[must_use]
    pub fn has_buffered_reply(&self) -> bool {
        self.reply_slot.has_buffered()
    }

    fn filter_current(&self, reply: PreviewReply) -> Option<PreviewReply> {
        if reply.revision == self.revision && self.active_target.as_ref() == Some(&reply.target_id)
        {
            Some(reply)
        } else {
            None
        }
    }
}

impl Drop for PreviewLoader {
    fn drop(&mut self) {
        self.active_cancel.store(true, Ordering::Release);
        self.job_slot.shutdown();
        self.reply_slot.close();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_preview_worker(
    detector: Arc<dyn PlaceholderDetector>,
    job_slot: Arc<LatestJobSlot>,
    reply_slot: Arc<ReplySlot>,
    on_reply: Option<PreviewReplySink>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("vane-preview".to_owned())
        .spawn(move || {
            while let Some(job) = job_slot.take_blocking() {
                if job.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let data = load_preview_with_detector(&job.item, detector.as_ref(), &job.cancel);
                if job.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let reply = PreviewReply {
                    revision: job.revision,
                    target_id: job.item.id,
                    data,
                };
                deliver_reply(reply, &reply_slot, on_reply.as_ref());
            }
        })
}

fn deliver_reply(reply: PreviewReply, reply_slot: &ReplySlot, on_reply: Option<&PreviewReplySink>) {
    if !reply_slot.store_if_current(reply) {
        return;
    }
    if let Some(sink) = on_reply
        && let Some(fresh) = reply_slot.take()
    {
        sink(fresh);
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

fn wait_unpoisoned<'a, T>(
    condvar: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    match condvar.wait(guard) {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

fn wait_timeout_unpoisoned<'a, T>(
    condvar: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    timeout: Duration,
) -> std::sync::MutexGuard<'a, T> {
    match condvar.wait_timeout(guard, timeout) {
        Ok((guard, _)) => guard,
        Err(poison) => poison.into_inner().0,
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Metadata};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use vane_core::query::TargetId;
    use vane_core::rank::{Item, Kind, Target, match_ranges_for};
    use vane_ui::panel::{PreviewBody, PreviewDetailKey, PreviewNotice, PreviewValue};

    use super::{PREVIEW_MAX_TEXT_BYTES, PreviewLoader, load_preview, load_preview_with_detector};
    use crate::local::roots::PlaceholderDetector;

    fn file_item(path: &Path) -> Item {
        Item {
            id: TargetId::for_path(path),
            kind: Kind::File,
            title: path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            detail: String::new(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score: 0,
            target: Target::Path(path.to_path_buf()),
        }
    }

    struct FlagAllPlaceholders {
        checks: Arc<AtomicUsize>,
    }

    impl PlaceholderDetector for FlagAllPlaceholders {
        fn is_placeholder(&self, _path: &Path, _metadata: &Metadata) -> bool {
            self.checks.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    #[test]
    fn text_preview_caps_buffer_at_16_kib_and_marks_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("large.txt");
        let content = "0123456789abcdef\n".repeat(3_000);
        fs::write(&path, &content).expect("write large text");

        let cancel = AtomicBool::new(false);
        let data = load_preview(&file_item(&path), &cancel);
        let PreviewBody::Text {
            lines,
            highlight_line,
            truncated,
        } = &data.body
        else {
            panic!("expected text body, got {:?}", data.body);
        };
        assert_eq!(*highlight_line, None);
        assert!(*truncated, "oversized file must be marked truncated");
        let text_bytes: usize = lines.iter().map(|line| line.text.len()).sum();
        assert!(
            text_bytes <= PREVIEW_MAX_TEXT_BYTES,
            "preview text buffer {text_bytes} exceeded 16 KiB cap"
        );
        assert!(!lines.is_empty());
    }

    #[test]
    fn rg_line_context_loads_surroundings_and_highlights_matched_span() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("engine.rs");
        let mut source = String::new();
        for n in 1..=200 {
            if n == 120 {
                source.push_str("    let answer = find_needle(input);\n");
            } else {
                source.push_str(&format!("// filler line {n}\n"));
            }
        }
        fs::write(&path, &source).expect("write source");

        let excerpt = "let answer = find_needle(input);";
        let ranges = match_ranges_for(excerpt, &[18, 19, 20, 21, 22, 23]);
        let item = Item {
            id: TargetId::for_line(&path, 120),
            kind: Kind::Line,
            title: excerpt.to_owned(),
            detail: "engine.rs:120".to_owned(),
            matches: vec![18, 19, 20, 21, 22, 23],
            match_ranges: ranges,
            badge: "L120".to_owned(),
            score: 100,
            target: Target::Line {
                path: path.clone(),
                line: 120,
                text: "    let answer = find_needle(input);".to_owned(),
            },
        };

        let cancel = AtomicBool::new(false);
        let data = load_preview(&item, &cancel);
        let PreviewBody::Text {
            lines,
            highlight_line,
            ..
        } = &data.body
        else {
            panic!("expected text body for rg hit, got {:?}", data.body);
        };
        assert_eq!(*highlight_line, Some(120));
        assert_eq!(lines[0].number, 114);
        let hit_line = lines
            .iter()
            .find(|line| line.number == 120)
            .expect("matched line 120 present");
        assert!(
            !hit_line.highlight_ranges.is_empty(),
            "matched rg line must carry span highlight ranges"
        );
        let span = &hit_line.highlight_ranges[0].bytes;
        assert_eq!(&hit_line.text[span.clone()], "needle");
        assert!(
            data.details.iter().any(|d| {
                d.key == PreviewDetailKey::Line && d.value == PreviewValue::Count(120)
            })
        );
    }

    #[test]
    fn cloud_placeholder_never_opens_or_hydrates_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cloud-doc.txt");
        fs::write(&path, "secret cloud content that must not be read").expect("write");

        let checks = Arc::new(AtomicUsize::new(0));
        let detector = FlagAllPlaceholders {
            checks: Arc::clone(&checks),
        };
        let cancel = AtomicBool::new(false);
        let data = load_preview_with_detector(&file_item(&path), &detector, &cancel);
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        assert_eq!(
            data.body,
            PreviewBody::Notice(PreviewNotice::CloudPlaceholder)
        );
    }

    #[test]
    fn images_binaries_folders_and_missing_paths_return_clean_cards() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img = dir.path().join("photo.png");
        fs::write(&img, [0x89_u8, b'P', b'N', b'G']).expect("write png");
        let bin = dir.path().join("blob.dat");
        fs::write(&bin, [0_u8, 1, 2, 3]).expect("write bin");
        fs::create_dir(dir.path().join("zeta")).expect("mkdir");

        let cancel = AtomicBool::new(false);

        let image_preview = load_preview(&file_item(&img), &cancel);
        assert_eq!(
            image_preview.body,
            PreviewBody::Notice(PreviewNotice::ImageDeferred)
        );

        let bin_preview = load_preview(&file_item(&bin), &cancel);
        assert_eq!(
            bin_preview.body,
            PreviewBody::Notice(PreviewNotice::BinaryFile)
        );

        let folder_preview = load_preview(&file_item(dir.path()), &cancel);
        let PreviewBody::Folder { entries, more } = folder_preview.body else {
            panic!("expected folder body");
        };
        assert_eq!(entries[0].name, "zeta");
        assert!(entries[0].is_dir);
        assert_eq!(more, 0);

        let missing = load_preview(
            &file_item(&PathBuf::from("nonexistent-vane-file.txt")),
            &cancel,
        );
        assert_eq!(missing.body, PreviewBody::Notice(PreviewNotice::Missing));
    }

    #[test]
    fn async_loader_drops_stale_replies_and_clears_buffers_on_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, "alpha preview text").expect("write a");
        fs::write(&b, "beta preview text").expect("write b");

        let mut loader = PreviewLoader::new().expect("spawn preview loader");
        let item_a = file_item(&a);
        let item_b = file_item(&b);

        let rev_a = loader.request(&item_a);
        let rev_b = loader.request(&item_b);
        assert!(rev_b > rev_a);

        let reply = loader
            .wait_next(Duration::from_secs(2))
            .expect("latest preview reply");
        assert_eq!(reply.revision, rev_b);
        assert_eq!(reply.target_id, item_b.id);

        // Request again, wait until worker completes, then cancel_and_clear releases buffers.
        let _rev_c = loader.request(&item_a);
        let _ = loader.wait_next(Duration::from_secs(2));
        loader.cancel_and_clear();
        assert!(!loader.has_buffered_reply());
        assert!(loader.poll().is_none());
    }

    #[test]
    fn non_file_items_return_structured_metadata_without_disk_io() {
        let cancel = AtomicBool::new(false);
        let app_item = Item {
            id: TargetId::for_app("editor"),
            kind: Kind::App,
            title: "Editor".to_owned(),
            detail: "Code editor".to_owned(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score: 0,
            target: Target::App(vane_core::rank::Launch::AppUserModelId(
                "Vane.Editor".to_owned(),
            )),
        };
        let app_preview = load_preview(&app_item, &cancel);
        assert_eq!(
            app_preview.body,
            PreviewBody::Notice(PreviewNotice::Description("Code editor".to_owned()))
        );
        assert!(app_preview.details.iter().any(|d| {
            d.key == PreviewDetailKey::Runs && d.value == PreviewValue::Text("Vane.Editor".into())
        }));

        let win_item = Item {
            id: TargetId::for_window(vane_core::query::WindowId(7)),
            kind: Kind::Window,
            title: "README.md".to_owned(),
            detail: "editor.exe".to_owned(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score: 0,
            target: Target::Window(vane_core::query::WindowTarget::from_hwnd(
                vane_core::query::WindowId(7),
            )),
        };
        let win_preview = load_preview(&win_item, &cancel);
        assert!(win_preview.details.iter().any(|d| {
            d.key == PreviewDetailKey::Where && d.value == PreviewValue::Text("editor.exe".into())
        }));
    }
}
