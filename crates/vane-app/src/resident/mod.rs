//! Resident single-instance wake IPC and system tray lifecycle for Vane.
//!
//! Ensures only one desktop instance runs per user session, forwards bounded `Show`
//! wake requests only after verifying same-user ownership, and maintains a
//! `TaskbarCreated`-resilient tray menu (`Open`, `Settings`, `Quit`).

pub mod app_icon;
pub mod tray;
pub mod wake;

#[cfg(windows)]
mod wake_windows;

#[cfg(windows)]
pub use tray::WindowsTray;
pub use tray::{
    TrayBackend, TrayCommand, TrayController, TrayError, run_modal_menu_without_borrow,
};
pub use wake::{
    AcquireOutcome, DEFAULT_SERVER_IO_TIMEOUT, DEFAULT_WAKE_ACK_TIMEOUT, EndpointOwner,
    MAX_WAKE_FRAME_BYTES, WAKE_ACK_RESPONSE, WAKE_SHOW_REQUEST, WakeClientConn, WakeCommand,
    WakeError, WakeListener, WakeServer, WakeServerConn, WakeTransport, acquire_or_wake,
    build_user_only_sddl, handle_wake_connection, parse_wake_ack, parse_wake_request,
    pipe_name_for_user, send_wake_to_existing,
};
#[cfg(windows)]
pub use wake_windows::WindowsWakeTransport;
