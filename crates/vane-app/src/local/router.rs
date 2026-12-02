//! Provider router coordinating `navo-index`, local fallback coverage, and `rg:` content search.
//!
//! Routes offline, `ACCESS_DENIED` (`AccountUnavailable`), and blocking-error (`Degraded`) index
//! outcomes to visibly labelled local fallback coverage, keeps `PIPE_BUSY` distinct with visible
//! temporary-busy copy, avoids fallback scans on empty healthy online replies, and evicts the
//! local walk cache as soon as the index recovers back to `Online`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use vane_core::query::{FileTerms, Intent};

use crate::index::{IndexAnswer, IndexClient, LinkStatus, Request, Status};
use crate::search::{SearchPatch, SearchProvider};

use super::content::{self, ContentConfig, ContentQuery, ContentReply};
use super::files::{FileHit, LOCAL_SEARCH_LIMIT, LocalFiles, fill_metadata, hits_to_items};

/// Visible index and local-fallback coverage state surfaced to the launcher UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverageStatus {
    /// Connected to `navo-index` and serving healthy indexed coverage.
    Online {
        /// Total indexed entries across volumes.
        files: u64,
        /// Lowest active build percentage across volumes, if building.
        building: Option<u8>,
        /// `true` when the service reports a protocol revision newer than known.
        unknown_revision: bool,
    },
    /// Temporary contention on the service's shared pipe instances (`PIPE_BUSY`).
    BusyTemporary,
    /// `navo-index` is offline or unreachable; serving visibly labelled local fallback coverage.
    LocalFallbackOffline {
        /// Number of reachable approved local roots.
        roots: usize,
        /// `true` when the local walk hit its depth, deadline, or 4 MiB cache limit.
        truncated: bool,
    },
    /// `navo-index` pipe DACL denied access (`ACCESS_DENIED`); serving local fallback coverage.
    LocalFallbackAccountUnavailable {
        /// Number of reachable approved local roots.
        roots: usize,
        /// `true` when the local walk hit its depth, deadline, or 4 MiB cache limit.
        truncated: bool,
    },
    /// `navo-index` reported a blocking volume error; serving local fallback coverage.
    LocalFallbackDegraded {
        /// Number of reachable approved local roots.
        roots: usize,
        /// `true` when the local walk hit its depth, deadline, or 4 MiB cache limit.
        truncated: bool,
        /// Number of volumes currently reporting blocking errors.
        degraded_volumes: usize,
    },
}

impl CoverageStatus {
    /// User-visible status copy describing current search coverage.
    #[must_use]
    pub const fn status_copy(&self) -> &'static str {
        match self {
            Self::Online {
                unknown_revision: false,
                ..
            } => "Indexed",
            Self::Online {
                unknown_revision: true,
                ..
            } => "Indexed (newer service revision)",
            Self::BusyTemporary => "Index busy — retrying shortly",
            Self::LocalFallbackOffline { .. } => "Local folders only — index offline",
            Self::LocalFallbackAccountUnavailable { .. } => {
                "Local folders only — index not available for this account"
            }
            Self::LocalFallbackDegraded { .. } => "Local folders only — index degraded",
        }
    }

    /// Stable Fluent localization key corresponding to this coverage state.
    #[must_use]
    pub const fn l10n_key(&self) -> &'static str {
        match self {
            Self::Online {
                unknown_revision: false,
                ..
            } => "coverage-online",
            Self::Online {
                unknown_revision: true,
                ..
            } => "coverage-online-unknown-revision",
            Self::BusyTemporary => "coverage-busy-temporary",
            Self::LocalFallbackOffline { .. } => "coverage-local-offline",
            Self::LocalFallbackAccountUnavailable { .. } => "coverage-local-account-unavailable",
            Self::LocalFallbackDegraded { .. } => "coverage-local-degraded",
        }
    }

    /// `true` when file results are currently served by local fallback coverage.
    #[must_use]
    pub const fn is_local_fallback(&self) -> bool {
        matches!(
            self,
            Self::LocalFallbackOffline { .. }
                | Self::LocalFallbackAccountUnavailable { .. }
                | Self::LocalFallbackDegraded { .. }
        )
    }

    /// `true` when healthy indexed coverage is active.
    #[must_use]
    pub const fn is_online(&self) -> bool {
        matches!(self, Self::Online { .. })
    }

    /// `true` when the service pipe is temporarily busy (`PIPE_BUSY`).
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(self, Self::BusyTemporary)
    }
}

/// Which backend satisfied a file-name search call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSource {
    /// Healthy `navo-index` query result.
    Index,
    /// Bounded local fallback walk over approved roots.
    Local,
    /// Service pipe was temporarily busy (`PIPE_BUSY`); no local fallback scan ran.
    Busy,
    /// Query was cancelled before completion.
    Cancelled,
}

/// Outcome of one routed file-name search call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchReply {
    /// Ranked file and folder hits.
    pub hits: Vec<FileHit>,
    /// Backend that produced [`Self::hits`].
    pub source: FileSource,
    /// Updated visible coverage status.
    pub coverage: CoverageStatus,
    /// `true` when cooperative cancellation interrupted the search.
    pub cancelled: bool,
}

/// Routes file queries between `IndexClient` and bounded `LocalFiles`, plus in-process `rg:`.
pub struct FileRouter {
    index: IndexClient,
    local: LocalFiles,
    content_config: ContentConfig,
    coverage: Mutex<CoverageStatus>,
}

impl FileRouter {
    /// Construct a router from an [`IndexClient`] and bounded [`LocalFiles`] walker.
    #[must_use]
    pub fn new(index: IndexClient, local: LocalFiles) -> Self {
        Self::with_content_config(index, local, ContentConfig::default())
    }

    /// Construct a router with custom in-process content search limits (used by tests).
    #[must_use]
    pub fn with_content_config(
        index: IndexClient,
        local: LocalFiles,
        content_config: ContentConfig,
    ) -> Self {
        let initial = CoverageStatus::LocalFallbackOffline {
            roots: local.roots().len(),
            truncated: false,
        };
        Self {
            index,
            local,
            content_config,
            coverage: Mutex::new(initial),
        }
    }

    /// Borrow the underlying [`IndexClient`].
    #[must_use]
    pub fn index_client(&self) -> &IndexClient {
        &self.index
    }

    /// Borrow the underlying [`LocalFiles`] walker and cache.
    #[must_use]
    pub fn local_files(&self) -> &LocalFiles {
        &self.local
    }

    /// Latest observable coverage status.
    #[must_use]
    pub fn coverage(&self) -> CoverageStatus {
        self.coverage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Connect on summon and evict stale local cache if the index is online.
    pub fn on_summon(&self) -> CoverageStatus {
        let link = self.index.on_summon();
        self.apply_link_status(&link)
    }

    /// Release the index pipe handle when the launcher hides.
    pub fn on_hide(&self) {
        self.index.on_hide();
    }

    /// Reconnect immediately to the index service, evicting local cache when online.
    pub fn reconnect(&self) -> CoverageStatus {
        let link = self.index.reconnect();
        self.apply_link_status(&link)
    }

    /// Refresh index service status, evicting local cache when online.
    pub fn refresh_status(&self) -> CoverageStatus {
        let link = self.index.refresh_status();
        self.apply_link_status(&link)
    }

    /// Probe index service status and immediately release the pipe handle afterward.
    pub fn probe_status_and_release(&self) -> CoverageStatus {
        let link = self.index.probe_status_and_release();
        self.apply_link_status(&link)
    }

    /// Search files and folders respecting explicit `use_index` and `use_local` provider toggles.
    pub fn search_files_with_toggles(
        &self,
        terms: &FileTerms,
        use_index: bool,
        use_local: bool,
        cancel: &AtomicBool,
    ) -> FileSearchReply {
        if cancel.load(Ordering::Acquire) {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage: self.coverage(),
                cancelled: true,
            };
        }
        if terms.is_empty() || (!use_index && !use_local) {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Index,
                coverage: self.coverage(),
                cancelled: false,
            };
        }
        if !use_index {
            return self.run_local_fallback(terms, cancel, |roots, truncated| {
                CoverageStatus::LocalFallbackOffline { roots, truncated }
            });
        }
        if use_local {
            return self.search_files(terms, cancel);
        }
        self.search_index_only(terms, cancel)
    }

    fn search_index_only(&self, terms: &FileTerms, cancel: &AtomicBool) -> FileSearchReply {
        let request = Request::from_search_terms(&terms.words, &terms.extensions);
        let cancel_fn = || cancel.load(Ordering::Acquire);
        let roots = self.local.roots().len();
        match self.index.search(&request, &cancel_fn) {
            IndexAnswer::Hits {
                hits,
                status,
                unknown_revision,
            } => self.handle_online_hits(hits, &status, unknown_revision, cancel),
            IndexAnswer::Degraded { status, .. } => {
                let coverage = CoverageStatus::LocalFallbackDegraded {
                    roots,
                    truncated: false,
                    degraded_volumes: count_degraded_volumes(&status),
                };
                self.set_coverage(coverage.clone());
                FileSearchReply {
                    hits: Vec::new(),
                    source: FileSource::Index,
                    coverage,
                    cancelled: false,
                }
            }
            IndexAnswer::Offline => {
                let coverage = CoverageStatus::LocalFallbackOffline {
                    roots,
                    truncated: false,
                };
                self.set_coverage(coverage.clone());
                FileSearchReply {
                    hits: Vec::new(),
                    source: FileSource::Index,
                    coverage,
                    cancelled: false,
                }
            }
            IndexAnswer::AccountUnavailable => {
                let coverage = CoverageStatus::LocalFallbackAccountUnavailable {
                    roots,
                    truncated: false,
                };
                self.set_coverage(coverage.clone());
                FileSearchReply {
                    hits: Vec::new(),
                    source: FileSource::Index,
                    coverage,
                    cancelled: false,
                }
            }
            IndexAnswer::Busy => {
                let coverage = CoverageStatus::BusyTemporary;
                self.set_coverage(coverage.clone());
                FileSearchReply {
                    hits: Vec::new(),
                    source: FileSource::Busy,
                    coverage,
                    cancelled: false,
                }
            }
            IndexAnswer::Cancelled => FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage: self.coverage(),
                cancelled: true,
            },
            IndexAnswer::RequestExceedsLimits => FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Index,
                coverage: self.coverage(),
                cancelled: false,
            },
        }
    }

    /// Search files and folders, routing offline, account-unavailable, and degraded states
    /// to visibly labelled local fallback coverage while preserving empty online results.
    pub fn search_files(&self, terms: &FileTerms, cancel: &AtomicBool) -> FileSearchReply {
        if cancel.load(Ordering::Acquire) {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage: self.coverage(),
                cancelled: true,
            };
        }
        if terms.is_empty() {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Index,
                coverage: self.coverage(),
                cancelled: false,
            };
        }

        let request = Request::from_search_terms(&terms.words, &terms.extensions);
        let cancel_fn = || cancel.load(Ordering::Acquire);
        match self.index.search(&request, &cancel_fn) {
            IndexAnswer::Hits {
                hits,
                status,
                unknown_revision,
            } => self.handle_online_hits(hits, &status, unknown_revision, cancel),
            IndexAnswer::Degraded { status, .. } => {
                let degraded_volumes = count_degraded_volumes(&status);
                self.run_local_fallback(terms, cancel, |roots, truncated| {
                    CoverageStatus::LocalFallbackDegraded {
                        roots,
                        truncated,
                        degraded_volumes,
                    }
                })
            }
            IndexAnswer::Offline => self.run_local_fallback(terms, cancel, |roots, truncated| {
                CoverageStatus::LocalFallbackOffline { roots, truncated }
            }),
            IndexAnswer::AccountUnavailable => {
                self.run_local_fallback(terms, cancel, |roots, truncated| {
                    CoverageStatus::LocalFallbackAccountUnavailable { roots, truncated }
                })
            }
            IndexAnswer::Busy => {
                let coverage = CoverageStatus::BusyTemporary;
                self.set_coverage(coverage.clone());
                FileSearchReply {
                    hits: Vec::new(),
                    source: FileSource::Busy,
                    coverage,
                    cancelled: false,
                }
            }
            IndexAnswer::Cancelled => FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage: self.coverage(),
                cancelled: true,
            },
            IndexAnswer::RequestExceedsLimits => FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Index,
                coverage: self.coverage(),
                cancelled: false,
            },
        }
    }

    /// Run an in-process `rg:` content search over approved local roots.
    #[must_use]
    pub fn search_contents(&self, query: &ContentQuery, cancel: &AtomicBool) -> ContentReply {
        content::search_with_config(
            self.local.roots(),
            query,
            self.content_config,
            self.local.placeholder_detector(),
            cancel,
        )
    }

    fn handle_online_hits(
        &self,
        raw_hits: Vec<crate::index::Hit>,
        status: &Status,
        unknown_revision: bool,
        cancel: &AtomicBool,
    ) -> FileSearchReply {
        self.local.evict_cache();
        let coverage = CoverageStatus::Online {
            files: status.total_entries(),
            building: status.min_building_progress(),
            unknown_revision,
        };
        self.set_coverage(coverage.clone());

        let mut hits: Vec<FileHit> = raw_hits
            .into_iter()
            .map(|hit| FileHit {
                is_dir: hit.is_dir(),
                path: PathBuf::from(hit.path),
                size: None,
                modified: None,
            })
            .collect();
        if !cancel.load(Ordering::Acquire) {
            let detector = self.local.placeholder_detector();
            fill_metadata(&mut hits, detector.as_ref());
        }
        FileSearchReply {
            hits,
            source: FileSource::Index,
            coverage,
            cancelled: cancel.load(Ordering::Acquire),
        }
    }

    fn run_local_fallback<F>(
        &self,
        terms: &FileTerms,
        cancel: &AtomicBool,
        make_status: F,
    ) -> FileSearchReply
    where
        F: FnOnce(usize, bool) -> CoverageStatus,
    {
        let summary = self.local.ensure_walked(cancel);
        let coverage = make_status(self.local.roots().len(), summary.truncated);
        self.set_coverage(coverage.clone());
        if summary.cancelled || cancel.load(Ordering::Acquire) {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage,
                cancelled: true,
            };
        }
        let mut hits = self.local.search(terms, LOCAL_SEARCH_LIMIT, cancel);
        if cancel.load(Ordering::Acquire) {
            return FileSearchReply {
                hits: Vec::new(),
                source: FileSource::Cancelled,
                coverage,
                cancelled: true,
            };
        }
        let detector = self.local.placeholder_detector();
        fill_metadata(&mut hits, detector.as_ref());
        FileSearchReply {
            hits,
            source: FileSource::Local,
            coverage,
            cancelled: false,
        }
    }

    fn apply_link_status(&self, link: &LinkStatus) -> CoverageStatus {
        let coverage = match link {
            LinkStatus::Online {
                service,
                files,
                building,
            } => {
                self.local.evict_cache();
                CoverageStatus::Online {
                    files: *files,
                    building: *building,
                    unknown_revision: service.unknown_revision,
                }
            }
            LinkStatus::Busy => CoverageStatus::BusyTemporary,
            LinkStatus::AccountUnavailable => CoverageStatus::LocalFallbackAccountUnavailable {
                roots: self.local.roots().len(),
                truncated: false,
            },
            LinkStatus::Degraded { status, .. } => CoverageStatus::LocalFallbackDegraded {
                roots: self.local.roots().len(),
                truncated: false,
                degraded_volumes: count_degraded_volumes(status),
            },
            LinkStatus::Offline
            | LinkStatus::Disconnected
            | LinkStatus::UnsupportedVersion { .. } => CoverageStatus::LocalFallbackOffline {
                roots: self.local.roots().len(),
                truncated: false,
            },
        };
        self.set_coverage(coverage.clone());
        coverage
    }

    fn set_coverage(&self, status: CoverageStatus) {
        *self.coverage.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }
}

impl SearchProvider for FileRouter {
    fn search(&self, intent: &Intent, cancel: &AtomicBool, emit: &mut dyn FnMut(SearchPatch)) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        match intent {
            Intent::Find { term, .. } => {
                let terms = FileTerms::parse(term);
                if terms.is_empty() {
                    return;
                }
                let reply = self.search_files(&terms, cancel);
                if reply.cancelled || cancel.load(Ordering::Acquire) {
                    return;
                }
                let (folders, files) = hits_to_items(&reply.hits, &terms, SystemTime::now());
                emit(SearchPatch::Folders(folders));
                emit(SearchPatch::Files(files));
            }
            Intent::Contents { pattern, regex } => {
                let query = ContentQuery::parse(pattern, *regex);
                let reply = self.search_contents(&query, cancel);
                if reply.status == content::ContentStatus::Cancelled
                    || cancel.load(Ordering::Acquire)
                {
                    return;
                }
                let items = content::to_items(&reply.hits);
                emit(SearchPatch::Lines {
                    items,
                    summary: reply.summary(),
                });
            }
            Intent::Browse | Intent::Calculate { .. } => {}
        }
    }
}

fn count_degraded_volumes(status: &Status) -> usize {
    status
        .volumes
        .iter()
        .filter(|volume| volume.has_blocking_error())
        .count()
}
