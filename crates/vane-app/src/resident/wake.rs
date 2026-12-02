//! Single-instance acquisition and bounded same-user wake IPC for Vane.
//!
//! Uses a session- and user-scoped pipe name (`\\.\pipe\vane-wake-<sid>-s<session>`)
//! with a strict current-user-only DACL, verifies same-user ownership on both ends,
//! accepts only the fixed bounded `Show` frame (never arbitrary argv), and recovers
//! cleanly from stale or abandoned endpoints.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Exact wire request frame for waking an existing Vane instance.
pub const WAKE_SHOW_REQUEST: &[u8] = b"VANE1SHOW\n";

/// Exact wire acknowledgement returned by the primary instance after accepting `Show`.
pub const WAKE_ACK_RESPONSE: &[u8] = b"VANE1ACK\n";

/// Hard upper bound on any wake request or acknowledgement frame.
pub const MAX_WAKE_FRAME_BYTES: usize = 16;

/// Default bounded wait for a secondary instance to receive a wake acknowledgement.
pub const DEFAULT_WAKE_ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// Default bounded per-connection read/write timeout on the primary wake server.
pub const DEFAULT_SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);

const MAX_OWNER_SID_LEN: usize = 128;
const MAX_ACQUIRE_ATTEMPTS: usize = 3;
/// Idle blocking wait per `accept` call (shutdown wakes it early), keeping the listener at far
/// below one wakeup per second.
const ACCEPT_IDLE_WAIT: Duration = Duration::from_secs(30);
/// Pause after a failed `accept` so a persistent OS error can never spin a CPU core.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(250);

/// Security identity of the local user and desktop session owning a wake endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointOwner {
    /// OS user identifier (Windows SID string such as `S-1-5-21-...`, or sanitized test ID).
    pub user_sid: String,
    /// Desktop session identifier isolating concurrent user sessions on one host.
    pub session_id: u32,
}

/// Bounded command accepted over the resident wake pipe.
///
/// Intentionally contains no payload or forwarded command-line arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeCommand {
    /// Summon and focus the existing resident launcher window.
    Show,
}

/// Errors produced during singleton acquisition, security checks, or wake framing.
#[derive(Debug, thiserror::Error)]
pub enum WakeError {
    /// User SID failed strict validation for pipe naming or SDDL construction.
    #[error("invalid user SID for wake endpoint")]
    InvalidOwnerSid,
    /// Primary wake endpoint is already held by another live instance.
    #[error("another Vane instance already owns the wake endpoint")]
    AlreadyRunning,
    /// Existing endpoint vanished or was abandoned before a connection completed.
    #[error("existing wake endpoint is stale or abandoned")]
    StaleEndpoint,
    /// Connected server process does not belong to the current user (fail-closed).
    #[error("wake server owner does not match current user")]
    UntrustedServer,
    /// Connected client process does not belong to the current user (fail-closed).
    #[error("wake client owner does not match current user")]
    UntrustedClient,
    /// Received wake request did not match the exact bounded `Show` command.
    #[error("malformed or unexpected wake request frame")]
    MalformedRequest,
    /// Primary instance returned an unexpected wake acknowledgement frame.
    #[error("malformed wake acknowledgement frame")]
    MalformedAck,
    /// Secondary instance did not receive a wake acknowledgement before the deadline.
    #[error("timed out waiting for wake acknowledgement")]
    AckTimedOut,
    /// Underlying operating-system I/O error.
    #[error("wake IPC I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Format the session- and user-scoped Windows named-pipe endpoint for `user_sid` and `session_id`.
///
/// Rejects empty, overlong, or unsafe SID strings so callers can never create global or
/// path-traversing pipe names.
pub fn pipe_name_for_user(user_sid: &str, session_id: u32) -> Result<String, WakeError> {
    if !is_valid_pipe_sid(user_sid) {
        return Err(WakeError::InvalidOwnerSid);
    }
    Ok(format!(r"\\.\pipe\vane-wake-{user_sid}-s{session_id}"))
}

/// Build a protected Windows SDDL string restricting pipe access strictly to `user_sid`.
///
/// Uses `D:P` (protected DACL, no inherited ACEs) granting Generic All only to `user_sid`.
pub fn build_user_only_sddl(user_sid: &str) -> Result<String, WakeError> {
    if !is_valid_windows_sid(user_sid) {
        return Err(WakeError::InvalidOwnerSid);
    }
    Ok(format!("D:P(A;;GA;;;{user_sid})"))
}

/// Validate a bounded wake request payload, accepting only the exact `Show` command.
pub fn parse_wake_request(bytes: &[u8]) -> Result<WakeCommand, WakeError> {
    if bytes == WAKE_SHOW_REQUEST {
        Ok(WakeCommand::Show)
    } else {
        Err(WakeError::MalformedRequest)
    }
}

/// Validate a bounded wake acknowledgement returned by the primary instance.
pub fn parse_wake_ack(bytes: &[u8]) -> Result<(), WakeError> {
    if bytes == WAKE_ACK_RESPONSE {
        Ok(())
    } else {
        Err(WakeError::MalformedAck)
    }
}

/// Server-side connection accepted from a secondary Vane instance.
pub trait WakeServerConn: Send {
    /// Query the connecting client process's owner identity (must fail closed on error).
    fn peer_owner(&self) -> Result<EndpointOwner, WakeError>;

    /// Read up to `buf.len()` bytes within `timeout`.
    fn read_bounded(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError>;

    /// Write exact acknowledgement bytes within `timeout`.
    fn write_ack(&mut self, ack: &[u8], timeout: Duration) -> Result<(), WakeError>;
}

/// Exclusive singleton listener bound to the current user's session wake endpoint.
pub trait WakeListener: Send + 'static {
    /// Connection type yielded for each incoming secondary-instance client.
    type Conn: WakeServerConn;

    /// Return a thread-safe signal that unblocks [`Self::accept`] during shutdown.
    fn shutdown_signal(&self) -> Arc<dyn Fn() + Send + Sync>;

    /// Wait up to `timeout` for the next client connection.
    ///
    /// Returns `Ok(None)` when `timeout` expires or shutdown has been signalled.
    fn accept(&mut self, timeout: Duration) -> Result<Option<Self::Conn>, WakeError>;
}

/// Client-side connection from a secondary Vane instance to the primary wake server.
pub trait WakeClientConn: Send {
    /// Verify the server process's owner identity before writing any bytes (fail-closed).
    fn server_owner(&self) -> Result<EndpointOwner, WakeError>;

    /// Send the bounded wake request frame within `timeout`.
    fn write_request(&mut self, frame: &[u8], timeout: Duration) -> Result<(), WakeError>;

    /// Read the bounded acknowledgement frame within `timeout`.
    fn read_ack(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError>;
}

/// Platform transport providing exclusive singleton bind and verified wake connect.
pub trait WakeTransport: Send + Sync {
    /// Primary listener type returned when this process wins singleton acquisition.
    type Listener: WakeListener;
    /// Client connection type used when waking an existing primary instance.
    type Client: WakeClientConn;

    /// Query the current process's user SID and desktop session ID.
    fn current_owner(&self) -> Result<EndpointOwner, WakeError>;

    /// Exclusively bind the first-instance endpoint restricted to `owner`.
    ///
    /// Returns `Err(WakeError::AlreadyRunning)` if another live instance owns it.
    fn bind_primary(
        &self,
        endpoint: &str,
        owner: &EndpointOwner,
    ) -> Result<Self::Listener, WakeError>;

    /// Connect to an existing instance's endpoint within `timeout`.
    ///
    /// Returns `Err(WakeError::StaleEndpoint)` when the endpoint vanished or is abandoned.
    fn connect_existing(
        &self,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<Self::Client, WakeError>;

    /// Clean up an abandoned endpoint before retrying primary bind.
    fn cleanup_stale(&self, _endpoint: &str, _owner: &EndpointOwner) -> Result<(), WakeError> {
        Ok(())
    }
}

/// Outcome of attempting to start Vane as a single-instance resident process.
pub enum AcquireOutcome {
    /// This process became the primary instance and owns the running wake server.
    Primary(WakeServer),
    /// Another instance owned by the same user was already running and acknowledged `Show`.
    WokeExisting,
}

/// Owned background wake server accepting verified same-user `Show` commands until dropped.
pub struct WakeServer {
    endpoint: String,
    owner: EndpointOwner,
    running: Arc<AtomicBool>,
    stop: Arc<dyn Fn() + Send + Sync>,
    join: Option<JoinHandle<()>>,
}

impl WakeServer {
    /// Spawn a background server thread owning `listener` and forwarding verified wakes.
    pub fn start<L, F>(
        mut listener: L,
        endpoint: String,
        owner: EndpointOwner,
        io_timeout: Duration,
        mut on_wake: F,
    ) -> Result<Self, WakeError>
    where
        L: WakeListener,
        F: FnMut(WakeCommand) + Send + 'static,
    {
        let running = Arc::new(AtomicBool::new(true));
        let stop = listener.shutdown_signal();
        let thread_running = Arc::clone(&running);
        let thread_owner = owner.clone();

        let join = thread::Builder::new()
            .name("vane-wake-srv".to_owned())
            .spawn(move || {
                run_wake_server_loop(
                    &mut listener,
                    &thread_running,
                    &thread_owner,
                    io_timeout,
                    &mut on_wake,
                );
            })?;

        Ok(Self {
            endpoint,
            owner,
            running,
            stop,
            join: Some(join),
        })
    }

    /// Session/user-scoped endpoint name owned by this server.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Security owner identity enforced by this server.
    #[must_use]
    pub const fn owner(&self) -> &EndpointOwner {
        &self.owner
    }
}

impl Drop for WakeServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        (self.stop)();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_wake_server_loop<L, F>(
    listener: &mut L,
    running: &AtomicBool,
    expected_owner: &EndpointOwner,
    io_timeout: Duration,
    on_wake: &mut F,
) where
    L: WakeListener,
    F: FnMut(WakeCommand),
{
    while running.load(Ordering::Acquire) {
        match listener.accept(ACCEPT_IDLE_WAIT) {
            Ok(Some(mut conn)) => {
                serve_accepted_conn(&mut conn, expected_owner, io_timeout, on_wake)
            }
            Ok(None) => {}
            Err(error) if running.load(Ordering::Acquire) => {
                tracing::warn!(%error, "wake listener accept failed");
                thread::sleep(ACCEPT_ERROR_BACKOFF);
            }
            Err(_) => {}
        }
    }
}

fn serve_accepted_conn<C, F>(
    conn: &mut C,
    expected_owner: &EndpointOwner,
    io_timeout: Duration,
    on_wake: &mut F,
) where
    C: WakeServerConn,
    F: FnMut(WakeCommand),
{
    match handle_wake_connection(conn, expected_owner, io_timeout) {
        Ok(command) => on_wake(command),
        Err(error) => tracing::warn!(%error, "rejected wake connection"),
    }
}

/// Process one accepted server connection: verify same-user peer, parse bounded `Show`, and ack.
pub fn handle_wake_connection<C: WakeServerConn>(
    conn: &mut C,
    expected_owner: &EndpointOwner,
    io_timeout: Duration,
) -> Result<WakeCommand, WakeError> {
    let peer = conn.peer_owner()?;
    if peer.user_sid != expected_owner.user_sid {
        return Err(WakeError::UntrustedClient);
    }

    let mut buf = [0u8; MAX_WAKE_FRAME_BYTES + 1];
    let count = conn.read_bounded(&mut buf, io_timeout)?;
    let command = parse_wake_request(&buf[..count])?;
    conn.write_ack(WAKE_ACK_RESPONSE, io_timeout)?;
    Ok(command)
}

/// Connect to an existing wake server, verify same-user owner first, send `Show`, and await ack.
pub fn send_wake_to_existing<T: WakeTransport>(
    transport: &T,
    endpoint: &str,
    expected_owner: &EndpointOwner,
    ack_timeout: Duration,
) -> Result<(), WakeError> {
    let mut client = transport.connect_existing(endpoint, ack_timeout)?;
    let server_owner = client.server_owner()?;
    if server_owner.user_sid != expected_owner.user_sid {
        return Err(WakeError::UntrustedServer);
    }

    client.write_request(WAKE_SHOW_REQUEST, ack_timeout)?;
    let mut ack_buf = [0u8; MAX_WAKE_FRAME_BYTES];
    let read_len = client.read_ack(&mut ack_buf, ack_timeout)?;
    parse_wake_ack(&ack_buf[..read_len])
}

/// Acquire the per-user singleton wake server, or wake the live existing instance with bounded ack.
///
/// Recovers cleanly when an abandoned/stale endpoint is encountered by cleaning it up and
/// retrying primary acquisition up to a bounded attempt count.
pub fn acquire_or_wake<T, F>(
    transport: &T,
    ack_timeout: Duration,
    on_wake: F,
) -> Result<AcquireOutcome, WakeError>
where
    T: WakeTransport,
    F: FnMut(WakeCommand) + Send + 'static,
{
    let owner = transport.current_owner()?;
    let endpoint = pipe_name_for_user(&owner.user_sid, owner.session_id)?;
    let mut on_wake = Some(on_wake);

    for _ in 0..MAX_ACQUIRE_ATTEMPTS {
        match transport.bind_primary(&endpoint, &owner) {
            Ok(listener) => {
                if let Some(callback) = on_wake.take() {
                    let server = WakeServer::start(
                        listener,
                        endpoint,
                        owner,
                        DEFAULT_SERVER_IO_TIMEOUT,
                        callback,
                    )?;
                    return Ok(AcquireOutcome::Primary(server));
                }
                return Err(WakeError::AlreadyRunning);
            }
            Err(WakeError::AlreadyRunning) => {
                match send_wake_to_existing(transport, &endpoint, &owner, ack_timeout) {
                    Ok(()) => return Ok(AcquireOutcome::WokeExisting),
                    Err(WakeError::StaleEndpoint) => {
                        transport.cleanup_stale(&endpoint, &owner)?;
                    }
                    Err(other) => return Err(other),
                }
            }
            Err(other) => return Err(other),
        }
    }

    Err(WakeError::StaleEndpoint)
}

fn is_valid_pipe_sid(user_sid: &str) -> bool {
    !user_sid.is_empty()
        && user_sid.len() <= MAX_OWNER_SID_LEN
        && user_sid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_windows_sid(user_sid: &str) -> bool {
    if user_sid.len() > MAX_OWNER_SID_LEN {
        return false;
    }
    let Some(rest) = user_sid.strip_prefix("S-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let mut count = 0usize;
    for part in &mut parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count >= 2
}
