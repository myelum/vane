//! Client state machine for the `navo-index` named-pipe service.
//!
//! Manages connect-on-summon / release-on-hide-or-idle lifecycle, `VersionV1`
//! handshakes, strictly increasing per-connection generations, cancel retention
//! with stale-frame dropping, and degraded/busy/account-unavailable states.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::wire::{Hit, MAX_HITS, Query, Request, Response, Status};
use super::{
    IDLE_RELEASE_AFTER, KNOWN_SERVICE_REVISION, MIN_SERVICE_REVISION, OFFLINE_RETRY_AFTER,
    PipeError, QUERY_TIMEOUT, connect_system_pipe,
};

/// Upper bound on stale pre-cancel frames skipped during one reply read.
const MAX_STALE_FRAMES: usize = 64;

/// Monotonic time source, injectable for deterministic tests.
pub trait Clock: Send + Sync {
    /// Return the current monotonic instant.
    fn now(&self) -> Instant;
}

/// Production monotonic clock backed by [`Instant::now`].
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// One framed pipe connection: [`super::windows::WindowsPipe`] in production, a fake in tests.
pub trait PipeTransport: Send {
    /// Encode and write one query frame before `deadline`.
    fn write_query(&mut self, query: &Query, deadline: Instant) -> Result<(), PipeError>;

    /// Read and decode one response frame before `deadline`, polling `cancel`.
    ///
    /// On [`PipeError::Cancelled`], the underlying pipe must stay open and frame-aligned.
    fn read_response(
        &mut self,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Response, PipeError>;
}

/// Factory opening a fresh verified transport connection.
pub type Connector = Box<dyn Fn() -> Result<Box<dyn PipeTransport>, PipeError> + Send + Sync>;

/// Service identity negotiated during the `VersionV1` handshake.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceInfo {
    /// Reported protocol revision (`>= 3`).
    pub revision: u32,
    /// Service build string reported by `VersionV1`.
    pub build: String,
    /// True when `revision > KNOWN_SERVICE_REVISION` so callers can display an unknown-revision badge.
    pub unknown_revision: bool,
}

/// Observable connection and coverage status of the index client.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LinkStatus {
    /// No pipe handle is currently held (idle or hidden).
    #[default]
    Disconnected,
    /// Connected and serving healthy index coverage.
    Online {
        /// Negotiated service version metadata.
        service: ServiceInfo,
        /// Total indexed entries across volumes.
        files: u64,
        /// Lowest active build percentage across volumes, if building.
        building: Option<u8>,
    },
    /// Connected, but at least one volume reports a blocking error.
    Degraded {
        /// Negotiated service version metadata.
        service: ServiceInfo,
        /// Full status carrying the blocking errors.
        status: Status,
    },
    /// Temporary contention on the service's 4 shared pipe instances (`PIPE_BUSY`).
    Busy,
    /// Service unavailable, disconnected, timed out, or untrusted owner.
    Offline,
    /// Pipe DACL denied access (`ACCESS_DENIED`): index not available for this account.
    AccountUnavailable,
    /// Peer reported a protocol revision `< 3` or closed the pipe on `VersionV1`.
    UnsupportedVersion {
        /// Reported revision if the peer answered `VersionV1`, else `None`.
        revision: Option<u32>,
    },
}

impl LinkStatus {
    /// True when the connected service reports a protocol revision newer than known.
    #[must_use]
    pub const fn is_unknown_revision(&self) -> bool {
        match self {
            Self::Online { service, .. } | Self::Degraded { service, .. } => {
                service.unknown_revision
            }
            Self::Disconnected
            | Self::Busy
            | Self::Offline
            | Self::AccountUnavailable
            | Self::UnsupportedVersion { .. } => false,
        }
    }
}

/// Outcome of one index search call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexAnswer {
    /// Healthy online hits (an empty `hits` vector is a genuine empty online result).
    Hits {
        /// Ranked search hits (at most [`MAX_HITS`]).
        hits: Vec<Hit>,
        /// Accompanying volume status (no blocking errors).
        status: Status,
        /// True when the service protocol revision is newer than known.
        unknown_revision: bool,
    },
    /// Service answered with a blocking error in `Status` (must be treated as degraded, not empty online).
    Degraded {
        /// Any partial hits returned alongside the error status.
        hits: Vec<Hit>,
        /// Status carrying the blocking volume error(s).
        status: Status,
        /// True when the service protocol revision is newer than known.
        unknown_revision: bool,
    },
    /// Query was cancelled; the pipe stayed open and stale replies will be dropped on the next query.
    Cancelled,
    /// All 4 pipe instances were busy during the 50 ms wait; temporary, not offline.
    Busy,
    /// Pipe DACL denied access for this Windows account.
    AccountUnavailable,
    /// Service offline, timed out, untrusted, or unsupported older revision.
    Offline,
    /// Request violated client-side caps and was rejected before touching the pipe.
    RequestExceedsLimits,
}

#[derive(Default)]
struct State {
    pipe: Option<Box<dyn PipeTransport>>,
    service: Option<ServiceInfo>,
    generation: u64,
    last_used: Option<Instant>,
    offline_attempted: Option<Instant>,
    status: LinkStatus,
}

impl State {
    fn drop_pipe(&mut self) {
        self.pipe = None;
        self.service = None;
        self.generation = 0;
        self.last_used = None;
    }

    fn mark_offline(&mut self, now: Instant) {
        self.drop_pipe();
        self.offline_attempted = Some(now);
        self.status = LinkStatus::Offline;
    }

    fn mark_unsupported(&mut self, revision: Option<u32>, now: Instant) {
        self.drop_pipe();
        self.offline_attempted = Some(now);
        self.status = LinkStatus::UnsupportedVersion { revision };
    }

    fn release_handle(&mut self) {
        self.drop_pipe();
        if matches!(
            self.status,
            LinkStatus::Online { .. } | LinkStatus::Degraded { .. } | LinkStatus::Busy
        ) {
            self.status = LinkStatus::Disconnected;
        }
    }
}

/// Thread-safe, blocking client for the `navo-index` service. Call off the UI thread.
pub struct IndexClient {
    connect: Connector,
    clock: Arc<dyn Clock>,
    offline_retry_after: Duration,
    idle_release_after: Duration,
    state: Mutex<State>,
}

impl IndexClient {
    /// Create a production client targeting the local `\\.\pipe\navo-index` service.
    #[must_use]
    pub fn service() -> Self {
        Self::with_connector(Box::new(connect_system_pipe), Arc::new(SystemClock))
    }

    /// Create a client with a custom transport connector and monotonic clock.
    #[must_use]
    pub fn with_connector(connect: Connector, clock: Arc<dyn Clock>) -> Self {
        Self {
            connect,
            clock,
            offline_retry_after: OFFLINE_RETRY_AFTER,
            idle_release_after: IDLE_RELEASE_AFTER,
            state: Mutex::new(State::default()),
        }
    }

    /// Current cached connection status.
    #[must_use]
    pub fn status(&self) -> LinkStatus {
        self.lock().status.clone()
    }

    /// True when an open pipe handle is currently held.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.lock().pipe.is_some()
    }

    /// Connect and run the `VersionV1` handshake when the launcher is summoned.
    pub fn on_summon(&self) -> LinkStatus {
        let mut state = self.lock();
        if let Err(error) = self.ensure_connected(&mut state) {
            tracing::debug!(%error, "index summon connect skipped or failed");
        }
        state.status.clone()
    }

    /// Release the pipe handle immediately when the launcher hides, freeing the shared slot.
    pub fn on_hide(&self) {
        self.lock().release_handle();
    }

    /// Release the pipe handle if it has stayed idle for at least [`IDLE_RELEASE_AFTER`].
    pub fn release_if_idle(&self) -> bool {
        let mut state = self.lock();
        if state.pipe.is_none() {
            return false;
        }
        let now = self.clock.now();
        if state
            .last_used
            .is_some_and(|at| now.saturating_duration_since(at) >= self.idle_release_after)
        {
            state.release_handle();
            return true;
        }
        false
    }

    /// Run a search query, enforcing client-side caps before touching the pipe.
    pub fn search(&self, request: &Request, cancel: &dyn Fn() -> bool) -> IndexAnswer {
        if request.is_control() || request.validate().is_err() {
            return IndexAnswer::RequestExceedsLimits;
        }
        if cancel() {
            return IndexAnswer::Cancelled;
        }
        let mut state = self.lock();
        if let Err(error) = self.ensure_connected(&mut state) {
            return answer_for_connect_error(&error);
        }
        let generation = match self.next_generation(&mut state) {
            Ok(gen_id) => gen_id,
            Err(error) => return answer_for_connect_error(&error),
        };
        self.execute_search(&mut state, request, generation, cancel)
    }

    /// Query `StatusV1` to refresh volume counts and blocking error state.
    pub fn refresh_status(&self) -> LinkStatus {
        let mut state = self.lock();
        if let Err(error) = self.ensure_connected(&mut state) {
            tracing::debug!(%error, "index status refresh connect failed");
            return state.status.clone();
        }
        let generation = match self.next_generation(&mut state) {
            Ok(gen_id) => gen_id,
            Err(_) => return state.status.clone(),
        };
        let deadline = self.clock.now() + QUERY_TIMEOUT;
        let query = Query {
            request: Request::status_v1(),
            generation,
        };
        let result = match state.pipe.as_mut() {
            Some(pipe) => pipe
                .write_query(&query, deadline)
                .and_then(|()| read_status_v1_reply(pipe.as_mut(), generation, deadline)),
            None => Err(PipeError::NotAvailable),
        };
        match result {
            Ok(status) => {
                let now = self.clock.now();
                state.last_used = Some(now);
                let service = state.service.clone().unwrap_or_default();
                state.status = status_to_link(service, &status);
            }
            Err(error) => {
                tracing::debug!(%error, "index status refresh failed");
                state.mark_offline(self.clock.now());
            }
        }
        state.status.clone()
    }

    /// Drop any open pipe, clear cooldown and account-unavailable state, and reconnect immediately.
    pub fn reconnect(&self) -> LinkStatus {
        {
            let mut state = self.lock();
            state.drop_pipe();
            state.offline_attempted = None;
            state.status = LinkStatus::Disconnected;
        }
        self.refresh_status()
    }

    /// Probe live service status and immediately release the pipe handle afterward.
    ///
    /// Prevents idle or Workbench status probes from retaining one of the 4 shared
    /// `navo-index` named-pipe instances.
    pub fn probe_status_and_release(&self) -> LinkStatus {
        let status = self.reconnect();
        self.on_hide();
        status
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ensure_connected(&self, state: &mut State) -> Result<(), PipeError> {
        let now = self.clock.now();
        if state.pipe.is_some() {
            let expired = state
                .last_used
                .is_some_and(|at| now.saturating_duration_since(at) >= self.idle_release_after);
            if !expired {
                return Ok(());
            }
            state.release_handle();
        }
        if matches!(state.status, LinkStatus::AccountUnavailable) {
            return Err(PipeError::AccessDenied);
        }
        if state
            .offline_attempted
            .is_some_and(|at| now.saturating_duration_since(at) < self.offline_retry_after)
        {
            return Err(PipeError::NotAvailable);
        }
        self.open_and_handshake(state, now)
    }

    fn open_and_handshake(&self, state: &mut State, now: Instant) -> Result<(), PipeError> {
        let mut pipe = match (self.connect)() {
            Ok(pipe) => pipe,
            Err(PipeError::Busy) => {
                state.status = LinkStatus::Busy;
                return Err(PipeError::Busy);
            }
            Err(PipeError::AccessDenied) => {
                state.drop_pipe();
                state.status = LinkStatus::AccountUnavailable;
                return Err(PipeError::AccessDenied);
            }
            Err(error) => {
                state.mark_offline(now);
                return Err(error);
            }
        };
        let service = match run_version_handshake(pipe.as_mut(), now + QUERY_TIMEOUT) {
            Ok(service) => service,
            Err(PipeError::UnsupportedVersion { revision }) => {
                state.mark_unsupported(revision, now);
                return Err(PipeError::UnsupportedVersion { revision });
            }
            Err(error) => {
                state.mark_offline(now);
                return Err(error);
            }
        };
        state.pipe = Some(pipe);
        state.generation = 1;
        state.last_used = Some(now);
        state.offline_attempted = None;
        state.service = Some(service.clone());
        state.status = LinkStatus::Online {
            service,
            files: 0,
            building: None,
        };
        Ok(())
    }

    fn next_generation(&self, state: &mut State) -> Result<u64, PipeError> {
        if let Some(next) = state.generation.checked_add(1) {
            state.generation = next;
            return Ok(next);
        }
        state.release_handle();
        self.ensure_connected(state)?;
        let next = state
            .generation
            .checked_add(1)
            .ok_or(PipeError::InvalidResponse)?;
        state.generation = next;
        Ok(next)
    }

    fn execute_search(
        &self,
        state: &mut State,
        request: &Request,
        generation: u64,
        cancel: &dyn Fn() -> bool,
    ) -> IndexAnswer {
        let deadline = self.clock.now() + QUERY_TIMEOUT;
        let query = Query {
            request: request.clone(),
            generation,
        };
        let Some(pipe) = state.pipe.as_mut() else {
            state.mark_offline(self.clock.now());
            return IndexAnswer::Offline;
        };
        if let Err(error) = pipe.write_query(&query, deadline) {
            tracing::debug!(%error, "index query write failed");
            state.mark_offline(self.clock.now());
            return IndexAnswer::Offline;
        }
        match read_search_reply(pipe.as_mut(), generation, deadline, cancel) {
            Ok((hits, status)) => {
                state.last_used = Some(self.clock.now());
                let service = state.service.clone().unwrap_or_default();
                let unknown_revision = service.unknown_revision;
                state.status = status_to_link(service, &status);
                if status.has_blocking_error() {
                    IndexAnswer::Degraded {
                        hits,
                        status,
                        unknown_revision,
                    }
                } else {
                    IndexAnswer::Hits {
                        hits,
                        status,
                        unknown_revision,
                    }
                }
            }
            Err(PipeError::Cancelled) => IndexAnswer::Cancelled,
            Err(error) => {
                tracing::debug!(%error, "index query read failed");
                state.mark_offline(self.clock.now());
                IndexAnswer::Offline
            }
        }
    }
}

fn run_version_handshake(
    pipe: &mut dyn PipeTransport,
    deadline: Instant,
) -> Result<ServiceInfo, PipeError> {
    let query = Query {
        request: Request::version_v1(),
        generation: 1,
    };
    pipe.write_query(&query, deadline)?;
    match pipe.read_response(deadline, &|| false) {
        Ok(Response::VersionV1 {
            generation: 1,
            revision,
            build,
        }) => {
            if revision < MIN_SERVICE_REVISION {
                return Err(PipeError::UnsupportedVersion {
                    revision: Some(revision),
                });
            }
            Ok(ServiceInfo {
                revision,
                build,
                unknown_revision: revision > KNOWN_SERVICE_REVISION,
            })
        }
        Ok(_) | Err(PipeError::NotAvailable | PipeError::Frame(_) | PipeError::InvalidResponse) => {
            Err(PipeError::UnsupportedVersion { revision: None })
        }
        Err(error) => Err(error),
    }
}

fn read_search_reply(
    pipe: &mut dyn PipeTransport,
    generation: u64,
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
) -> Result<(Vec<Hit>, Status), PipeError> {
    let mut hits: Option<Vec<Hit>> = None;
    let mut status: Option<Status> = None;
    let mut stale_seen = 0usize;

    loop {
        let frame = pipe.read_response(deadline, cancel)?;
        let found = frame.generation();
        if found < generation {
            stale_seen += 1;
            if stale_seen > MAX_STALE_FRAMES {
                return Err(PipeError::InvalidResponse);
            }
            continue;
        }
        if found > generation {
            return Err(PipeError::InvalidResponse);
        }
        match frame {
            Response::Hits { hits: batch, .. } if hits.is_none() && batch.len() <= MAX_HITS => {
                hits = Some(batch);
            }
            Response::Status { status: update, .. } if status.is_none() => {
                status = Some(update);
            }
            _ => return Err(PipeError::InvalidResponse),
        }
        if hits.is_some() && status.is_some() {
            return Ok((hits.unwrap_or_default(), status.unwrap_or_default()));
        }
    }
}

fn read_status_v1_reply(
    pipe: &mut dyn PipeTransport,
    generation: u64,
    deadline: Instant,
) -> Result<Status, PipeError> {
    let mut stale_seen = 0usize;
    loop {
        let frame = pipe.read_response(deadline, &|| false)?;
        let found = frame.generation();
        if found < generation {
            stale_seen += 1;
            if stale_seen > MAX_STALE_FRAMES {
                return Err(PipeError::InvalidResponse);
            }
            continue;
        }
        return match frame {
            Response::StatusV1 {
                generation: got,
                status,
            } if got == generation => Ok(status),
            _ => Err(PipeError::InvalidResponse),
        };
    }
}

fn status_to_link(service: ServiceInfo, status: &Status) -> LinkStatus {
    if status.has_blocking_error() {
        LinkStatus::Degraded {
            service,
            status: status.clone(),
        }
    } else {
        LinkStatus::Online {
            service,
            files: status.total_entries(),
            building: status.min_building_progress(),
        }
    }
}

fn answer_for_connect_error(error: &PipeError) -> IndexAnswer {
    match error {
        PipeError::Busy => IndexAnswer::Busy,
        PipeError::AccessDenied => IndexAnswer::AccountUnavailable,
        PipeError::RequestExceedsLimits => IndexAnswer::RequestExceedsLimits,
        PipeError::Cancelled => IndexAnswer::Cancelled,
        PipeError::NotAvailable
        | PipeError::UntrustedOwner
        | PipeError::TimedOut
        | PipeError::InvalidResponse
        | PipeError::UnsupportedVersion { .. }
        | PipeError::Frame(_)
        | PipeError::Io(_) => IndexAnswer::Offline,
    }
}
