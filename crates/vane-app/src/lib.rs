//! Application runtime services and background coordinators for Vane.
//!
//! Owns platform integrations and background I/O clients outside the GPUI-free core.

pub mod catalog;
pub mod clipboard;
pub mod dispatch;
pub mod host;
pub mod index;
pub mod local;
pub mod preview;
pub mod resident;
pub mod search;
pub mod settings;
