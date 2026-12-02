//! Read-only client for the `navo-index` Windows named-pipe service.
//!
//! Owns its wire format, client state machine, and Win32 transport without
//! depending on any external service crate.

pub mod client;
#[cfg(windows)]
pub mod windows;
pub mod wire;

use std::time::Duration;

pub use client::{
    Clock, Connector, IndexAnswer, IndexClient, LinkStatus, PipeTransport, ServiceInfo, SystemClock,
};
pub use wire::{
    FrameError, Hit, MAX_EXT_COUNT, MAX_EXT_JOINED_BYTES, MAX_FRAME_BYTES, MAX_HITS,
    MAX_QUERY_TERMS, MAX_TERM_BYTES, Query, QueryTerm, Request, Response, SIZES_UNKNOWN_PREFIX,
    Status, VolumeStatus, hit_flags,
};

/// Local Windows named pipe exposed by the `navo-index` service.
pub const PIPE_NAME: &str = r"\\.\pipe\navo-index";

/// Maximum time to wait for a free pipe instance out of the service's 4 shared slots.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

/// Maximum time to wait for a query write or reply read on an open pipe.
pub const QUERY_TIMEOUT: Duration = Duration::from_millis(200);

/// Minimum service protocol revision accepted by this client.
pub const MIN_SERVICE_REVISION: u32 = 3;

/// Highest service protocol revision explicitly known to this client.
pub const KNOWN_SERVICE_REVISION: u32 = 3;

/// Minimum delay between automatic reconnect attempts while the service is offline.
pub const OFFLINE_RETRY_AFTER: Duration = Duration::from_secs(5);

/// Inactivity window after which an idle pipe handle is released voluntarily.
pub const IDLE_RELEASE_AFTER: Duration = Duration::from_secs(15);

/// Errors produced by the index pipe transport and protocol client.
#[derive(Debug, thiserror::Error)]
pub enum PipeError {
    /// Service is stopped, not installed, or disconnected unexpectedly.
    #[error("index service not available")]
    NotAvailable,
    /// All shared pipe instances remained busy for the connect timeout window.
    #[error("index service pipe instances are busy")]
    Busy,
    /// Pipe DACL rejected the current Windows user account (`ERROR_ACCESS_DENIED`).
    #[error("index not available for this account")]
    AccessDenied,
    /// Pipe server security owner is not `LocalSystem`.
    #[error("index pipe owner is not LocalSystem")]
    UntrustedOwner,
    /// Read or write did not complete before its deadline.
    #[error("index service timed out")]
    TimedOut,
    /// Operation was cancelled before completion; the pipe remains open.
    #[error("index pipe operation cancelled")]
    Cancelled,
    /// Server sent an unexpected, duplicate, or out-of-order response frame.
    #[error("unexpected index service response")]
    InvalidResponse,
    /// Caller supplied a query exceeding client-side safety caps.
    #[error("index query exceeds client limits")]
    RequestExceedsLimits,
    /// Service reported a protocol revision older than [`MIN_SERVICE_REVISION`].
    #[error("index service protocol revision is unsupported")]
    UnsupportedVersion {
        /// Reported revision when the server replied to `VersionV1`, or `None` if it closed the pipe.
        revision: Option<u32>,
    },
    /// Wire framing or bounded postcard deserialization error.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// Underlying operating-system I/O error.
    #[error("index pipe I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// Connects to the local `navo-index` service pipe on Windows; always unavailable elsewhere.
pub fn connect_system_pipe() -> Result<Box<dyn PipeTransport>, PipeError> {
    #[cfg(windows)]
    {
        let pipe = windows::WindowsPipe::connect()?;
        Ok(Box::new(pipe))
    }
    #[cfg(not(windows))]
    {
        Err(PipeError::NotAvailable)
    }
}
