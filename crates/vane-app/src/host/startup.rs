//! Single-instance startup for the resident host.
//!
//! Acquires the per-user wake singleton before any window or GPUI work. A second launch wakes
//! the running instance and exits; the primary relays verified `Show` wakes into the resident
//! UI as [`HostCommand::Summon`], including a wake that arrives before the window is ready.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use vane_ui::summon::{HostCommand, HostCommander};

use crate::resident::{
    AcquireOutcome, DEFAULT_WAKE_ACK_TIMEOUT, WakeCommand, WakeError, WakeServer, WakeTransport,
    acquire_or_wake,
};

/// Result of the single-instance check performed at process start.
pub enum Singleton {
    /// This process owns the wake endpoint; keep the server alive for the process lifetime.
    Primary(WakeServer),
    /// An existing instance acknowledged the wake; this process must exit cleanly.
    WokeExisting,
    /// An existing instance owns the endpoint but never acknowledged; do not start a duplicate.
    Unresponsive,
    /// Singleton IPC is unavailable here; run without a wake endpoint.
    Unavailable,
}

impl Singleton {
    /// `true` when this process must not start a resident host.
    #[must_use]
    pub const fn should_exit(&self) -> bool {
        matches!(self, Self::WokeExisting | Self::Unresponsive)
    }
}

enum RelayState {
    /// Resident UI is not ready yet; remember the newest wake.
    Detached { pending: Option<Instant> },
    /// Resident UI is ready; forward wakes straight to it.
    Attached(HostCommander),
}

/// Bridges wake-server threads to the resident UI command channel, buffering early wakes.
pub struct WakeRelay {
    state: Mutex<RelayState>,
}

impl WakeRelay {
    /// Create a relay that buffers wakes until [`WakeRelay::attach`] runs.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RelayState::Detached { pending: None }),
        })
    }

    /// Connect the resident UI and replay a wake that arrived while it was starting.
    pub fn attach(&self, commander: HostCommander) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let RelayState::Detached {
            pending: Some(received_at),
        } = *state
        {
            let _ = commander.try_send(HostCommand::Summon { received_at });
        }
        *state = RelayState::Attached(commander);
    }

    /// Forward one verified wake request without ever blocking the wake-server thread.
    pub fn on_wake(&self, command: WakeCommand) {
        let WakeCommand::Show = command;
        let received_at = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *state {
            RelayState::Detached { pending } => *pending = Some(received_at),
            RelayState::Attached(commander) => {
                let _ = commander.try_send(HostCommand::Summon { received_at });
            }
        }
    }
}

/// Acquire the singleton on `transport`, or wake the live instance, relaying wakes to `relay`.
pub fn acquire_singleton<T: WakeTransport>(transport: &T, relay: &Arc<WakeRelay>) -> Singleton {
    let sink = Arc::clone(relay);
    match acquire_or_wake(transport, DEFAULT_WAKE_ACK_TIMEOUT, move |command| {
        sink.on_wake(command);
    }) {
        Ok(AcquireOutcome::Primary(server)) => Singleton::Primary(server),
        Ok(AcquireOutcome::WokeExisting) => Singleton::WokeExisting,
        Err(WakeError::AckTimedOut) => {
            tracing::warn!("existing Vane instance did not acknowledge the wake request");
            Singleton::Unresponsive
        }
        Err(error) => {
            tracing::warn!(%error, "single-instance wake unavailable; continuing without it");
            Singleton::Unavailable
        }
    }
}

/// Run the singleton check against the platform transport (Windows named pipe).
#[cfg(windows)]
pub fn acquire_platform_singleton(relay: &Arc<WakeRelay>) -> Singleton {
    acquire_singleton(&crate::resident::WindowsWakeTransport, relay)
}

/// Run the singleton check against the platform transport (none on this host).
#[cfg(not(windows))]
pub fn acquire_platform_singleton(_relay: &Arc<WakeRelay>) -> Singleton {
    Singleton::Unavailable
}
