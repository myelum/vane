//! Windows named-pipe transport for the read-only `navo-index` client.
//!
//! Opens only local `\\.\pipe\navo-index` with non-impersonating SQOS flags,
//! verifies `LocalSystem` ownership before sending any bytes, and performs
//! bounded overlapped I/O with safe cancel draining.

use std::ffi::c_void;
use std::io as std_io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{IsWellKnownSid, OWNER_SECURITY_INFORMATION, WinLocalSystemSid};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_DATA, OPEN_EXISTING, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::client::PipeTransport;
use super::wire::{self, FrameError, Query, Response};
use super::{CONNECT_TIMEOUT, PIPE_NAME, PipeError};

/// Maximum wait slice in milliseconds when polling a cancellation predicate.
const CANCEL_POLL_MS: u32 = 10;

/// Verified client handle to the local `navo-index` Windows named pipe.
pub struct WindowsPipe {
    handle: OwnedHandle,
    incoming: Incoming,
}

struct Incoming {
    bytes: Vec<u8>,
    filled: usize,
}

impl Default for Incoming {
    fn default() -> Self {
        Self {
            bytes: vec![0; 4],
            filled: 0,
        }
    }
}

impl WindowsPipe {
    /// Open local `\\.\pipe\navo-index` non-impersonating and verify `LocalSystem` owner.
    pub fn connect() -> Result<Self, PipeError> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let pipe = open_before(PIPE_NAME, deadline)?;
        verify_local_system_owner(pipe.raw())?;
        Ok(pipe)
    }

    /// Test-only seam allowing a custom pipe name and owner verifier; absent in release builds.
    #[cfg(test)]
    pub(crate) fn connect_test_with_owner_check<F>(
        name: &str,
        deadline: Instant,
        verify_owner: F,
    ) -> Result<Self, PipeError>
    where
        F: FnOnce(HANDLE) -> Result<(), PipeError>,
    {
        let pipe = open_before(name, deadline)?;
        verify_owner(pipe.raw())?;
        Ok(pipe)
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    fn write_all(&self, mut bytes: &[u8], deadline: Instant) -> Result<(), PipeError> {
        while !bytes.is_empty() {
            let count = self.write_some(bytes, deadline)?;
            if count == 0 || count > bytes.len() {
                return Err(PipeError::NotAvailable);
            }
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn write_some(&self, bytes: &[u8], deadline: Instant) -> Result<usize, PipeError> {
        let len = u32::try_from(bytes.len()).map_err(|_| PipeError::Frame(FrameError::TooLarge))?;
        let count = Operation::new(self.raw())?.run(
            |state| {
                // SAFETY: `bytes` stays live and readable until the operation completes or drains.
                unsafe { WriteFile(self.raw(), bytes.as_ptr(), len, ptr::null_mut(), state) }
            },
            deadline,
            &|| false,
        )?;
        usize::try_from(count).map_err(|_| PipeError::InvalidResponse)
    }
}

fn read_some(
    handle: HANDLE,
    bytes: &mut [u8],
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
) -> Result<usize, PipeError> {
    let len = u32::try_from(bytes.len()).map_err(|_| PipeError::InvalidResponse)?;
    let count = Operation::new(handle)?.run(
        |state| {
            // SAFETY: `bytes` stays live and writable until the operation completes or drains.
            unsafe { ReadFile(handle, bytes.as_mut_ptr(), len, ptr::null_mut(), state) }
        },
        deadline,
        cancel,
    )?;
    let count = usize::try_from(count).map_err(|_| PipeError::InvalidResponse)?;
    if count > bytes.len() {
        return Err(PipeError::InvalidResponse);
    }
    Ok(count)
}

impl PipeTransport for WindowsPipe {
    fn write_query(&mut self, query: &Query, deadline: Instant) -> Result<(), PipeError> {
        let frame = wire::encode_query(query)?;
        self.write_all(&frame, deadline)
    }

    fn read_response(
        &mut self,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Response, PipeError> {
        loop {
            if cancel() {
                return Err(PipeError::Cancelled);
            }
            if self.incoming.filled == 4 && self.incoming.bytes.len() == 4 {
                let length = wire::payload_length(&self.incoming.bytes)?;
                let total = length
                    .checked_add(4)
                    .ok_or(PipeError::Frame(FrameError::TooLarge))?;
                self.incoming.bytes.resize(total, 0);
            }
            if self.incoming.filled == self.incoming.bytes.len() {
                let result = wire::decode_response(&self.incoming.bytes).map_err(PipeError::from);
                self.incoming = Incoming::default();
                return result;
            }
            let handle = self.raw();
            let filled = self.incoming.filled;
            let count = read_some(handle, &mut self.incoming.bytes[filled..], deadline, cancel);
            match count {
                Ok(0) | Err(PipeError::NotAvailable) if self.incoming.filled > 0 => {
                    return Err(PipeError::Frame(FrameError::Truncated));
                }
                Ok(0) => return Err(PipeError::NotAvailable),
                Ok(read_bytes) => self.incoming.filled += read_bytes,
                Err(error) => return Err(error),
            }
        }
    }
}

fn open_before(name: &str, deadline: Instant) -> Result<WindowsPipe, PipeError> {
    let wide_name = wide(name);
    let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    loop {
        // SAFETY: `wide_name` is NUL-terminated; optional pointers are NULL; returned handle is owned.
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                FILE_GENERIC_READ | FILE_WRITE_DATA,
                0,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(WindowsPipe {
                handle: owned_handle(handle),
                incoming: Incoming::default(),
            });
        }
        match classify_open_error(std_io::Error::last_os_error().raw_os_error()) {
            OpenOutcome::Busy => {}
            OpenOutcome::Fail(error) => return Err(error),
        }
        let wait_ms = remaining_ms(deadline).map_err(|_| PipeError::Busy)?;
        // SAFETY: `wide_name` stays NUL-terminated and live for this bounded wait.
        if unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms) } == 0 {
            return Err(classify_wait_error(
                std_io::Error::last_os_error().raw_os_error(),
            ));
        }
        remaining_ms(deadline).map_err(|_| PipeError::Busy)?;
    }
}

fn verify_local_system_owner(handle: HANDLE) -> Result<(), PipeError> {
    let mut owner = ptr::null_mut();
    let mut descriptor = SecurityDescriptorGuard(ptr::null_mut());
    // SAFETY: `handle` is live; output pointers are valid; `descriptor` frees the LocalAlloc buffer.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor.0,
        )
    };
    if status != 0 || owner.is_null() {
        return Err(PipeError::UntrustedOwner);
    }
    // SAFETY: `owner` points into the live security descriptor owned by `descriptor`.
    if unsafe { IsWellKnownSid(owner, WinLocalSystemSid) } == 0 {
        return Err(PipeError::UntrustedOwner);
    }
    Ok(())
}

struct SecurityDescriptorGuard(*mut c_void);

impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        // SAFETY: uniquely owns the LocalAlloc security descriptor (NULL is a documented no-op).
        unsafe { LocalFree(self.0) };
    }
}

struct Operation {
    handle: HANDLE,
    state: Box<OVERLAPPED>,
    _event: OwnedHandle,
    pending: bool,
}

impl Operation {
    fn new(handle: HANDLE) -> Result<Self, PipeError> {
        let event = create_manual_event()?;
        Ok(Self {
            handle,
            state: Box::new(OVERLAPPED {
                hEvent: event.as_raw_handle(),
                ..OVERLAPPED::default()
            }),
            _event: event,
            pending: false,
        })
    }

    fn run(
        &mut self,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<u32, PipeError> {
        if cancel() {
            return Err(PipeError::Cancelled);
        }
        remaining_ms(deadline)?;
        if start(&mut *self.state) == 0 {
            let code = std_io::Error::last_os_error()
                .raw_os_error()
                .and_then(|raw| u32::try_from(raw).ok());
            if code != Some(ERROR_IO_PENDING) {
                return Err(io_error());
            }
        }
        self.pending = true;
        self.wait(deadline, cancel)
    }

    fn wait(&mut self, deadline: Instant, cancel: &dyn Fn() -> bool) -> Result<u32, PipeError> {
        loop {
            if cancel() {
                return self.abort(PipeError::Cancelled);
            }
            let Ok(remaining) = remaining_ms(deadline) else {
                return self.abort(PipeError::TimedOut);
            };
            let wait_ms = remaining.min(CANCEL_POLL_MS);
            // SAFETY: `self.state.hEvent` is a valid manual-reset event owned by `self._event`.
            match unsafe { WaitForSingleObject(self.state.hEvent, wait_ms) } {
                WAIT_OBJECT_0 => return self.complete(),
                WAIT_TIMEOUT => continue,
                _ => return self.abort(io_error()),
            }
        }
    }

    fn complete(&mut self) -> Result<u32, PipeError> {
        let mut transferred = 0;
        // SAFETY: event signalled completion; `self.handle` and heap `self.state` remain live.
        let completed =
            unsafe { GetOverlappedResult(self.handle, &*self.state, &mut transferred, 0) };
        self.pending = false;
        if completed == 0 {
            return Err(io_error());
        }
        Ok(transferred)
    }

    fn abort(&mut self, reason: PipeError) -> Result<u32, PipeError> {
        let mut transferred = 0;
        // SAFETY: cancels and synchronously drains pending I/O before releasing buffer or OVERLAPPED.
        let completed = unsafe {
            CancelIoEx(self.handle, &*self.state);
            GetOverlappedResult(self.handle, &*self.state, &mut transferred, 1)
        };
        self.pending = false;
        if completed != 0 {
            return Ok(transferred);
        }
        Err(reason)
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.abort(PipeError::Cancelled);
        }
    }
}

enum OpenOutcome {
    Busy,
    Fail(PipeError),
}

fn classify_open_error(raw_code: Option<i32>) -> OpenOutcome {
    match raw_code.and_then(|code| u32::try_from(code).ok()) {
        Some(ERROR_PIPE_BUSY) => OpenOutcome::Busy,
        Some(ERROR_ACCESS_DENIED) => OpenOutcome::Fail(PipeError::AccessDenied),
        _ => OpenOutcome::Fail(PipeError::NotAvailable),
    }
}

fn classify_wait_error(raw_code: Option<i32>) -> PipeError {
    match raw_code.and_then(|code| u32::try_from(code).ok()) {
        Some(ERROR_SEM_TIMEOUT | ERROR_PIPE_BUSY) => PipeError::Busy,
        Some(ERROR_ACCESS_DENIED) => PipeError::AccessDenied,
        _ => PipeError::NotAvailable,
    }
}

fn create_manual_event() -> Result<OwnedHandle, PipeError> {
    // SAFETY: creates an unnamed manual-reset event initially unsignalled and uniquely owned.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return Err(io_error());
    }
    Ok(owned_handle(event))
}

fn owned_handle(handle: HANDLE) -> OwnedHandle {
    // SAFETY: caller passes a newly created, valid, uniquely owned Win32 kernel handle once.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn remaining_ms(deadline: Instant) -> Result<u32, PipeError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(PipeError::TimedOut)?;
    let clamped = remaining.as_millis().clamp(1, u128::from(u32::MAX - 1));
    u32::try_from(clamped).map_err(|_| PipeError::TimedOut)
}

fn io_error() -> PipeError {
    let error = std_io::Error::last_os_error();
    match error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
    {
        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED) => {
            PipeError::NotAvailable
        }
        Some(ERROR_ACCESS_DENIED) => PipeError::AccessDenied,
        _ => PipeError::Io(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_and_wait_errors_map_busy_access_denied_and_offline() {
        assert!(matches!(
            classify_open_error(Some(ERROR_PIPE_BUSY as i32)),
            OpenOutcome::Busy
        ));
        assert!(matches!(
            classify_open_error(Some(ERROR_ACCESS_DENIED as i32)),
            OpenOutcome::Fail(PipeError::AccessDenied)
        ));
        assert!(matches!(
            classify_open_error(Some(2)),
            OpenOutcome::Fail(PipeError::NotAvailable)
        ));
        assert!(matches!(
            classify_wait_error(Some(ERROR_SEM_TIMEOUT as i32)),
            PipeError::Busy
        ));
        assert!(matches!(
            classify_wait_error(Some(ERROR_ACCESS_DENIED as i32)),
            PipeError::AccessDenied
        ));
        assert!(matches!(
            classify_wait_error(Some(2)),
            PipeError::NotAvailable
        ));
    }

    #[test]
    fn wide_appends_nul_terminator() {
        let encoded = wide(PIPE_NAME);
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).expect("valid utf-16"),
            PIPE_NAME
        );
    }

    #[test]
    fn test_seam_rejects_missing_pipe_and_null_handle_fails_closed() {
        let result = WindowsPipe::connect_test_with_owner_check(
            r"\\.\pipe\vane-nonexistent-f9-test-pipe",
            Instant::now(),
            |_handle| Ok(()),
        );
        assert!(matches!(result, Err(PipeError::NotAvailable)));
        assert!(matches!(
            verify_local_system_owner(ptr::null_mut()),
            Err(PipeError::UntrustedOwner)
        ));
    }
}
