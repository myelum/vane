//! Windows named-pipe transport for Vane's single-instance wake IPC.
//!
//! Creates a single-instance local named pipe with `FILE_FLAG_FIRST_PIPE_INSTANCE`,
//! `PIPE_REJECT_REMOTE_CLIENTS`, and a protected DACL restricted strictly to the current
//! user's SID. Client connections verify the server process's user SID before sending bytes.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND,
    ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
    ERROR_SEM_TIMEOUT, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_WRITE_DATA, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::wake::{
    EndpointOwner, WakeClientConn, WakeError, WakeListener, WakeServerConn, WakeTransport,
    build_user_only_sddl,
};

const PIPE_BUFFER_BYTES: u32 = 64;
const PIPE_DEFAULT_TIMEOUT_MS: u32 = 500;
const WAIT_OBJECT_1: u32 = WAIT_OBJECT_0 + 1;

/// Production Windows named-pipe wake transport scoped to the current user and session.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsWakeTransport;

impl WakeTransport for WindowsWakeTransport {
    type Listener = WindowsWakeListener;
    type Client = WindowsWakeClient;

    fn current_owner(&self) -> Result<EndpointOwner, WakeError> {
        // SAFETY: `GetCurrentProcessId` reads the current process identifier without FFI invariants.
        let pid = unsafe { GetCurrentProcessId() };
        // SAFETY: `GetCurrentProcess` returns the constant current-process pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        owner_from_process(process, pid)
    }

    fn bind_primary(
        &self,
        endpoint: &str,
        owner: &EndpointOwner,
    ) -> Result<Self::Listener, WakeError> {
        let sddl = build_user_only_sddl(&owner.user_sid)?;
        let sd = SecurityDescriptor::from_sddl(&sddl)?;
        let wide_name = wide(endpoint);
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.ptr(),
            bInheritHandle: 0,
        };
        let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED;
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

        // SAFETY: `wide_name` is NUL-terminated and `sa` points to a live security descriptor.
        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                pipe_mode,
                1,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                PIPE_DEFAULT_TIMEOUT_MS,
                &raw const sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(classify_bind_error(io::Error::last_os_error()));
        }
        let shutdown_event = Arc::new(create_manual_event()?);
        Ok(WindowsWakeListener {
            pipe: owned_handle(handle),
            shutdown_event,
        })
    }

    fn connect_existing(
        &self,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<Self::Client, WakeError> {
        let wide_name = wide(endpoint);
        let deadline = Instant::now() + timeout;
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;

        loop {
            // SAFETY: `wide_name` is NUL-terminated; returned handle is uniquely owned on success.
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
                return Ok(WindowsWakeClient {
                    pipe: owned_handle(handle),
                });
            }
            let error = io::Error::last_os_error();
            let code = error.raw_os_error().and_then(|c| u32::try_from(c).ok());
            if code == Some(ERROR_FILE_NOT_FOUND) {
                return Err(WakeError::StaleEndpoint);
            }
            if code != Some(ERROR_PIPE_BUSY) {
                return Err(WakeError::Io(error));
            }
            let wait_ms = remaining_ms(deadline).ok_or(WakeError::AckTimedOut)?;
            // SAFETY: `wide_name` stays NUL-terminated for the bounded wait call.
            if unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms) } == 0 {
                return Err(classify_connect_wait_error(io::Error::last_os_error()));
            }
        }
    }
}

/// Exclusive Windows named-pipe listener accepting same-user wake requests.
pub struct WindowsWakeListener {
    pipe: OwnedHandle,
    shutdown_event: Arc<OwnedHandle>,
}

impl WakeListener for WindowsWakeListener {
    type Conn = WindowsWakeServerConn;

    fn shutdown_signal(&self) -> Arc<dyn Fn() + Send + Sync> {
        let event = Arc::clone(&self.shutdown_event);
        Arc::new(move || {
            // SAFETY: `event` is a live manual-reset Win32 event handle.
            unsafe {
                let _ = SetEvent(event.as_raw_handle());
            }
        })
    }

    fn accept(&mut self, timeout: Duration) -> Result<Option<Self::Conn>, WakeError> {
        let io_event = create_manual_event()?;
        let mut overlapped = Box::new(OVERLAPPED {
            hEvent: io_event.as_raw_handle(),
            ..OVERLAPPED::default()
        });
        let raw_pipe = self.pipe.as_raw_handle();

        // SAFETY: `overlapped` is heap-pinned and remains alive until drained or completed.
        let connected = unsafe { ConnectNamedPipe(raw_pipe, &raw mut *overlapped) };
        if connected != 0 {
            return Ok(Some(WindowsWakeServerConn { pipe: raw_pipe }));
        }

        let code = io::Error::last_os_error()
            .raw_os_error()
            .and_then(|c| u32::try_from(c).ok());
        match code {
            Some(ERROR_PIPE_CONNECTED) => Ok(Some(WindowsWakeServerConn { pipe: raw_pipe })),
            Some(ERROR_IO_PENDING) => wait_connect_overlapped(
                raw_pipe,
                io_event.as_raw_handle(),
                self.shutdown_event.as_raw_handle(),
                &overlapped,
                timeout,
            ),
            _ => Err(WakeError::Io(io::Error::last_os_error())),
        }
    }
}

fn wait_connect_overlapped(
    raw_pipe: HANDLE,
    io_event: HANDLE,
    shutdown_event: HANDLE,
    overlapped: &OVERLAPPED,
    timeout: Duration,
) -> Result<Option<WindowsWakeServerConn>, WakeError> {
    let handles = [io_event, shutdown_event];
    let wait_ms = duration_ms(timeout);
    // SAFETY: Both event handles stay live for the duration of `WaitForMultipleObjects`.
    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_ms) };
    if wait == WAIT_OBJECT_0 {
        let mut ignored = 0u32;
        // SAFETY: Event signalled completion; drains final overlapped status.
        let ok = unsafe { GetOverlappedResult(raw_pipe, overlapped, &raw mut ignored, 0) };
        if ok != 0 {
            return Ok(Some(WindowsWakeServerConn { pipe: raw_pipe }));
        }
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    cancel_and_drain(raw_pipe, overlapped);
    if wait == WAIT_OBJECT_1 || wait == WAIT_TIMEOUT {
        Ok(None)
    } else {
        Err(WakeError::Io(io::Error::last_os_error()))
    }
}

/// Active server-side pipe connection; disconnects the client automatically on drop.
pub struct WindowsWakeServerConn {
    pipe: HANDLE,
}

// SAFETY: Access to the single server pipe instance is serialized by `WindowsWakeListener::accept`.
unsafe impl Send for WindowsWakeServerConn {}

impl Drop for WindowsWakeServerConn {
    fn drop(&mut self) {
        // SAFETY: `self.pipe` is the live server pipe owned by `WindowsWakeListener`.
        unsafe {
            let _ = DisconnectNamedPipe(self.pipe);
        }
    }
}

impl WakeServerConn for WindowsWakeServerConn {
    fn peer_owner(&self) -> Result<EndpointOwner, WakeError> {
        let mut client_pid = 0u32;
        // SAFETY: `self.pipe` is a connected server named pipe handle.
        if unsafe { GetNamedPipeClientProcessId(self.pipe, &raw mut client_pid) } == 0 {
            return Err(WakeError::UntrustedClient);
        }
        owner_from_pid(client_pid).map_err(|_| WakeError::UntrustedClient)
    }

    fn read_bounded(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError> {
        overlapped_read(self.pipe, buf, timeout)
    }

    fn write_ack(&mut self, ack: &[u8], timeout: Duration) -> Result<(), WakeError> {
        overlapped_write_all(self.pipe, ack, timeout)?;
        // SAFETY: Flushes the bounded ack before `DisconnectNamedPipe` runs on drop.
        unsafe {
            let _ = FlushFileBuffers(self.pipe);
        }
        Ok(())
    }
}

/// Client-side Windows named-pipe handle used by a secondary instance to wake the primary.
pub struct WindowsWakeClient {
    pipe: OwnedHandle,
}

impl WakeClientConn for WindowsWakeClient {
    fn server_owner(&self) -> Result<EndpointOwner, WakeError> {
        let mut server_pid = 0u32;
        // SAFETY: `self.pipe` is an open named-pipe client handle.
        if unsafe { GetNamedPipeServerProcessId(self.pipe.as_raw_handle(), &raw mut server_pid) }
            == 0
        {
            return Err(WakeError::UntrustedServer);
        }
        owner_from_pid(server_pid).map_err(|_| WakeError::UntrustedServer)
    }

    fn write_request(&mut self, frame: &[u8], timeout: Duration) -> Result<(), WakeError> {
        self.grant_foreground_to_server();
        overlapped_write_all(self.pipe.as_raw_handle(), frame, timeout)
    }

    fn read_ack(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError> {
        overlapped_read(self.pipe.as_raw_handle(), buf, timeout)
    }
}

impl WindowsWakeClient {
    /// Let the primary instance take foreground focus: this freshly launched process holds the
    /// foreground right, while the idle resident does not and would otherwise only flash.
    fn grant_foreground_to_server(&self) {
        let mut server_pid = 0u32;
        // SAFETY: `self.pipe` is an open named-pipe client handle.
        let queried =
            unsafe { GetNamedPipeServerProcessId(self.pipe.as_raw_handle(), &raw mut server_pid) };
        if queried != 0 {
            // SAFETY: Plain Win32 call; a failure only means the primary may not foreground itself.
            unsafe {
                let _ = AllowSetForegroundWindow(server_pid);
            }
        }
    }
}

struct SecurityDescriptor(*mut c_void);

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> Result<Self, WakeError> {
        let wide_sddl = wide(sddl);
        let mut ptr_sd: *mut c_void = ptr::null_mut();
        // SAFETY: `wide_sddl` is NUL-terminated; allocated SD is freed via `LocalFree` in `Drop`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut ptr_sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 || ptr_sd.is_null() {
            return Err(WakeError::Io(io::Error::last_os_error()));
        }
        Ok(Self(ptr_sd))
    }

    const fn ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by Win32 `LocalAlloc` via SDDL conversion.
        unsafe {
            let _ = LocalFree(self.0);
        }
    }
}

struct LocalWideString(*mut u16);

impl Drop for LocalWideString {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by Win32 `ConvertSidToStringSidW`.
        unsafe {
            let _ = LocalFree(self.0.cast::<c_void>());
        }
    }
}

fn owner_from_pid(pid: u32) -> Result<EndpointOwner, WakeError> {
    // SAFETY: Requests minimal query rights strictly to read the process token user SID.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    let handle = owned_handle(raw);
    owner_from_process(handle.as_raw_handle(), pid)
}

fn owner_from_process(process: HANDLE, pid: u32) -> Result<EndpointOwner, WakeError> {
    let mut session_id = 0u32;
    // SAFETY: Writes the desktop session ID for `pid` into `session_id`.
    if unsafe { ProcessIdToSessionId(pid, &raw mut session_id) } == 0 {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: Opens read-only token handle for `process`; wrapped in `OwnedHandle` immediately.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut raw_token) } == 0 {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    let token = owned_handle(raw_token);
    let user_sid = query_token_user_sid(token.as_raw_handle())?;
    Ok(EndpointOwner {
        user_sid,
        session_id,
    })
}

fn query_token_user_sid(token: HANDLE) -> Result<String, WakeError> {
    let mut needed = 0u32;
    // SAFETY: First call queries required buffer length for `TokenUser`.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &raw mut needed);
    }
    if needed < size_of::<TOKEN_USER>() as u32 {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has size `needed` bytes as reported by Win32.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            needed,
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `buf` holds a Win32 `TOKEN_USER` structure at offset 0.
    let token_user = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut raw_str: *mut u16 = ptr::null_mut();
    // SAFETY: `token_user.User.Sid` points into `buf`, which stays live during conversion.
    if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &raw mut raw_str) } == 0
        || raw_str.is_null()
    {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    let guard = LocalWideString(raw_str);
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 buffer owned by `guard`.
    while unsafe { *guard.0.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` stops at the NUL terminator inside the valid Win32 allocation.
    let slice = unsafe { std::slice::from_raw_parts(guard.0, len) };
    String::from_utf16(slice).map_err(|_| WakeError::InvalidOwnerSid)
}

fn overlapped_read(handle: HANDLE, buf: &mut [u8], timeout: Duration) -> Result<usize, WakeError> {
    let len = u32::try_from(buf.len()).map_err(|_| WakeError::MalformedRequest)?;
    let event = create_manual_event()?;
    let mut overlapped = Box::new(OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..OVERLAPPED::default()
    });
    // SAFETY: `buf` and heap-pinned `overlapped` stay live until completion or synchronous drain.
    let ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr(),
            len,
            ptr::null_mut(),
            &raw mut *overlapped,
        )
    };
    let transferred = finish_overlapped(handle, event.as_raw_handle(), &overlapped, ok, timeout)?;
    Ok(transferred as usize)
}

fn overlapped_write_all(
    handle: HANDLE,
    mut bytes: &[u8],
    timeout: Duration,
) -> Result<(), WakeError> {
    let deadline = Instant::now() + timeout;
    while !bytes.is_empty() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(WakeError::AckTimedOut)?;
        let len = u32::try_from(bytes.len()).map_err(|_| WakeError::MalformedRequest)?;
        let event = create_manual_event()?;
        let mut overlapped = Box::new(OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..OVERLAPPED::default()
        });
        // SAFETY: `bytes` and `overlapped` stay live until completion or synchronous drain.
        let ok = unsafe {
            WriteFile(
                handle,
                bytes.as_ptr(),
                len,
                ptr::null_mut(),
                &raw mut *overlapped,
            )
        };
        let written =
            finish_overlapped(handle, event.as_raw_handle(), &overlapped, ok, remaining)? as usize;
        if written == 0 || written > bytes.len() {
            return Err(WakeError::StaleEndpoint);
        }
        bytes = &bytes[written..];
    }
    Ok(())
}

fn finish_overlapped(
    handle: HANDLE,
    event: HANDLE,
    overlapped: &OVERLAPPED,
    immediate_ok: i32,
    timeout: Duration,
) -> Result<u32, WakeError> {
    if immediate_ok == 0 {
        let error = io::Error::last_os_error();
        let code = error.raw_os_error().and_then(|c| u32::try_from(c).ok());
        if code != Some(ERROR_IO_PENDING) {
            return Err(classify_io_error(error));
        }
    }
    // SAFETY: `event` is owned by the caller for the entire wait.
    match unsafe { WaitForSingleObject(event, duration_ms(timeout)) } {
        WAIT_OBJECT_0 => {
            let mut transferred = 0u32;
            // SAFETY: Event signalled completion; retrieves final transferred byte count.
            let ok = unsafe { GetOverlappedResult(handle, overlapped, &raw mut transferred, 0) };
            if ok == 0 {
                return Err(classify_io_error(io::Error::last_os_error()));
            }
            Ok(transferred)
        }
        WAIT_TIMEOUT => {
            cancel_and_drain(handle, overlapped);
            Err(WakeError::AckTimedOut)
        }
        _ => {
            cancel_and_drain(handle, overlapped);
            Err(WakeError::Io(io::Error::last_os_error()))
        }
    }
}

fn cancel_and_drain(handle: HANDLE, overlapped: &OVERLAPPED) {
    let mut ignored = 0u32;
    // SAFETY: Cancels pending I/O and synchronously drains it before caller drops `OVERLAPPED`.
    unsafe {
        let _ = CancelIoEx(handle, overlapped);
        let _ = GetOverlappedResult(handle, overlapped, &raw mut ignored, 1);
    }
}

fn classify_bind_error(error: io::Error) -> WakeError {
    match error.raw_os_error().and_then(|c| u32::try_from(c).ok()) {
        Some(ERROR_ACCESS_DENIED | ERROR_ALREADY_EXISTS | ERROR_PIPE_BUSY) => {
            WakeError::AlreadyRunning
        }
        _ => WakeError::Io(error),
    }
}

fn classify_connect_wait_error(error: io::Error) -> WakeError {
    match error.raw_os_error().and_then(|c| u32::try_from(c).ok()) {
        Some(ERROR_FILE_NOT_FOUND) => WakeError::StaleEndpoint,
        Some(ERROR_SEM_TIMEOUT | ERROR_PIPE_BUSY) => WakeError::AckTimedOut,
        _ => WakeError::Io(error),
    }
}

fn classify_io_error(error: io::Error) -> WakeError {
    match error.raw_os_error().and_then(|c| u32::try_from(c).ok()) {
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => WakeError::StaleEndpoint,
        _ => WakeError::Io(error),
    }
}

fn create_manual_event() -> Result<OwnedHandle, WakeError> {
    // SAFETY: Creates an unnamed manual-reset event uniquely owned by caller.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return Err(WakeError::Io(io::Error::last_os_error()));
    }
    Ok(owned_handle(event))
}

fn owned_handle(handle: HANDLE) -> OwnedHandle {
    // SAFETY: Caller hands over a newly created, uniquely owned Win32 kernel handle.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn duration_ms(timeout: Duration) -> u32 {
    let ms = timeout.as_millis().clamp(1, u128::from(u32::MAX - 1));
    u32::try_from(ms).unwrap_or(PIPE_DEFAULT_TIMEOUT_MS)
}

fn remaining_ms(deadline: Instant) -> Option<u32> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    Some(duration_ms(remaining))
}
