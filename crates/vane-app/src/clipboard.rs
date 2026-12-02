//! Minimal audited clipboard writer for `CF_HDROP` file drops and `CF_UNICODETEXT`.
//!
//! Encodes Win32 `DROPFILES` buffers (`pFiles = 20`, `fWide = 1`, NUL-separated UTF-16LE paths
//! with double-NUL terminator) and UTF-16LE text payloads with bounded streaming caps.
//! Every Win32 clipboard owner window, clipboard lock, and `HGLOBAL` allocation is managed
//! with strict RAII teardown (`CloseClipboard` before `DestroyWindow`, `HGLOBAL` transferred
//! to Windows strictly upon `SetClipboardData` success).

use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use thiserror::Error;
#[cfg(not(windows))]
use vane_core::verbatim::strip_verbatim;
#[cfg(windows)]
use vane_core::verbatim::{VERBATIM_HEAD_UNITS, strip_verbatim_wide};

/// Exact byte length of the Win32 `DROPFILES` header (`pFiles: u32, pt: POINT, fNC: BOOL, fWide: BOOL`).
pub const DROPFILES_HEADER_SIZE: usize = 20;

/// Upper bound on encoded clipboard payloads (16 MiB) to prevent runaway allocations.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

const OPEN_RETRIES: usize = 5;
#[cfg(windows)]
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Typed error returned when encoding or writing a clipboard payload fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClipboardError {
    /// Refused to write an empty `CF_HDROP` file list.
    #[error("cannot copy an empty file list to clipboard")]
    EmptyFileList,
    /// A file path was empty or contained an embedded NUL code unit.
    #[error("invalid clipboard file path: {}", .0.display())]
    InvalidPath(PathBuf),
    /// Unicode text contained an embedded NUL scalar.
    #[error("clipboard text contains an embedded NUL character")]
    InvalidText,
    /// Encoded payload exceeded [`MAX_CLIPBOARD_BYTES`].
    #[error("clipboard payload exceeds maximum allowed size")]
    PayloadTooLarge,
    /// Creating a message-only Win32 owner window for `OpenClipboard` failed.
    #[error("failed to create clipboard owner window (code {code})")]
    OwnerWindowFailed {
        /// Win32 `GetLastError` code.
        code: u32,
    },
    /// Win32 `GlobalAlloc` returned null.
    #[error("failed to allocate global clipboard memory")]
    AllocationFailed,
    /// Win32 `GlobalLock` returned null.
    #[error("failed to lock global clipboard memory")]
    LockFailed,
    /// Win32 `OpenClipboard` failed after bounded retries.
    #[error("failed to open Windows clipboard (code {code})")]
    OpenFailed {
        /// Win32 `GetLastError` code.
        code: u32,
    },
    /// Win32 `EmptyClipboard` failed.
    #[error("failed to empty Windows clipboard (code {code})")]
    EmptyFailed {
        /// Win32 `GetLastError` code.
        code: u32,
    },
    /// Win32 `SetClipboardData` rejected the prepared handle.
    #[error("failed to commit Windows clipboard data (code {code})")]
    SetDataFailed {
        /// Win32 `GetLastError` code.
        code: u32,
    },
    /// Native Windows clipboard API is unavailable on this host platform.
    #[error("native Windows clipboard writer is unsupported on this platform")]
    UnsupportedPlatform,
}

/// Platform capability boundary for writing Unicode text and `CF_HDROP` file lists.
pub trait ClipboardWriter: Send + Sync + 'static {
    /// Write plain UTF-16 Unicode text (`CF_UNICODETEXT`) to the clipboard.
    fn write_text(&self, text: &str) -> Result<(), ClipboardError>;

    /// Write one or more file/folder paths as a `CF_HDROP` shell drop list.
    fn write_files(&self, paths: &[PathBuf]) -> Result<(), ClipboardError>;
}

/// Encode `paths` into a Win32 `CF_HDROP` (`DROPFILES`) little-endian binary buffer.
///
/// Enforces [`MAX_CLIPBOARD_BYTES`] incrementally while encoding UTF-16 code units so
/// oversized inputs never allocate unbounded buffers.
pub fn encode_cf_hdrop(paths: &[PathBuf]) -> Result<Vec<u8>, ClipboardError> {
    if paths.is_empty() {
        return Err(ClipboardError::EmptyFileList);
    }

    // Reserve 2 bytes for the final NUL of the double-NUL terminator.
    let max_before_final_nul = MAX_CLIPBOARD_BYTES.saturating_sub(2);
    let mut out = Vec::with_capacity(DROPFILES_HEADER_SIZE + 64);
    let header_size_u32 =
        u32::try_from(DROPFILES_HEADER_SIZE).map_err(|_| ClipboardError::PayloadTooLarge)?;
    out.extend_from_slice(&header_size_u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE

    for path in paths {
        append_bounded_path_utf16(path, max_before_final_nul, &mut out)?;
        // Per-path NUL terminator.
        push_bounded_u16(0, max_before_final_nul, &mut out)?;
    }
    // Second NUL completes the double-NUL terminator required by CF_HDROP.
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

/// Encode `text` into a NUL-terminated UTF-16LE buffer suitable for `CF_UNICODETEXT`.
///
/// Enforces [`MAX_CLIPBOARD_BYTES`] incrementally while encoding UTF-16 code units.
pub fn encode_cf_unicodetext(text: &str) -> Result<Vec<u8>, ClipboardError> {
    let max_before_nul = MAX_CLIPBOARD_BYTES.saturating_sub(2);
    let initial_cap = text
        .len()
        .saturating_mul(2)
        .saturating_add(2)
        .min(MAX_CLIPBOARD_BYTES);
    let mut out = Vec::with_capacity(initial_cap);
    for unit in text.encode_utf16() {
        if unit == 0 {
            return Err(ClipboardError::InvalidText);
        }
        push_bounded_u16(unit, max_before_nul, &mut out)?;
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn push_bounded_u16(unit: u16, max_bytes: usize, out: &mut Vec<u8>) -> Result<(), ClipboardError> {
    if out.len().saturating_add(2) > max_bytes {
        return Err(ClipboardError::PayloadTooLarge);
    }
    out.extend_from_slice(&unit.to_le_bytes());
    Ok(())
}

fn append_bounded_path_utf16(
    path: &Path,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), ClipboardError> {
    if path.as_os_str().is_empty() {
        return Err(ClipboardError::InvalidPath(path.to_path_buf()));
    }
    let start_len = out.len();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        // Strip a `\\?\` verbatim prefix first: Explorer and `GetFileDropList()` reject it.
        let mut units = path.as_os_str().encode_wide();
        let mut head = [0u16; VERBATIM_HEAD_UNITS];
        let mut filled = 0;
        for slot in &mut head {
            let Some(unit) = units.next() else { break };
            *slot = unit;
            filled += 1;
        }
        let plain_head = strip_verbatim_wide(&head[..filled]);
        for unit in plain_head.iter().copied().chain(units) {
            if unit == 0 {
                return Err(ClipboardError::InvalidPath(path.to_path_buf()));
            }
            push_bounded_u16(unit, max_bytes, out)?;
        }
    }
    #[cfg(not(windows))]
    {
        let lossy = path.to_string_lossy();
        for unit in strip_verbatim(&lossy).encode_utf16() {
            if unit == 0 {
                return Err(ClipboardError::InvalidPath(path.to_path_buf()));
            }
            push_bounded_u16(unit, max_bytes, out)?;
        }
    }
    if out.len() == start_len {
        return Err(ClipboardError::InvalidPath(path.to_path_buf()));
    }
    Ok(())
}

/// Low-level clipboard session contract enforcing non-null owner HWND and ordered RAII cleanup.
pub trait ClipboardSessionOps {
    /// Native owner window handle (`HWND` on Windows).
    type Owner: Copy;
    /// Native global memory handle (`HGLOBAL` on Windows).
    type Mem: Copy;

    /// Create a valid message-only owner window on the calling thread.
    fn create_owner(&mut self) -> Result<Self::Owner, u32>;

    /// Destroy the message-only owner window after `close_clipboard`.
    fn destroy_owner(&mut self, owner: Self::Owner);

    /// Return `true` only when `owner` is a valid non-null window handle.
    fn is_valid_owner(&self, owner: Self::Owner) -> bool;

    /// Allocate and populate a moveable memory handle from `bytes`.
    fn alloc_mem(&mut self, bytes: &[u8]) -> Result<Self::Mem, ClipboardError>;

    /// Free an uncommitted memory handle on any error path before `set_clipboard_data` succeeds.
    fn free_mem(&mut self, mem: Self::Mem);

    /// Open the clipboard associated with the non-null `owner` window.
    fn open_clipboard(&mut self, owner: Self::Owner) -> Result<(), u32>;

    /// Close the currently open clipboard before destroying `owner`.
    fn close_clipboard(&mut self);

    /// Empty the open clipboard so `owner` becomes the active clipboard owner.
    fn empty_clipboard(&mut self) -> Result<(), u32>;

    /// Transfer `mem` ownership to Windows under `format` (only on `Ok(())`).
    fn set_clipboard_data(&mut self, format: u32, mem: Self::Mem) -> Result<(), u32>;
}

/// Execute one complete Win32 clipboard write with strict owner-window and handle RAII guarantees.
///
/// Guarantees:
/// 1. `OpenClipboard` is ALWAYS called with a live, non-null message-only owner HWND;
/// 2. `EmptyClipboard` and `SetClipboardData` run strictly while that owner HWND is alive;
/// 3. `CloseClipboard` ALWAYS runs BEFORE `DestroyWindow(owner)`;
/// 4. Allocated `HGLOBAL` memory is freed on every failure path and never freed after `SetClipboardData` succeeds.
pub fn write_clipboard_with_ops<O: ClipboardSessionOps>(
    ops: &mut O,
    format: u32,
    bytes: &[u8],
    retry_delay: Duration,
) -> Result<(), ClipboardError> {
    let owner = ops
        .create_owner()
        .map_err(|code| ClipboardError::OwnerWindowFailed { code })?;
    if !ops.is_valid_owner(owner) {
        return Err(ClipboardError::OwnerWindowFailed { code: 0 });
    }

    let result = write_with_live_owner(ops, owner, format, bytes, retry_delay);
    ops.destroy_owner(owner);
    result
}

fn write_with_live_owner<O: ClipboardSessionOps>(
    ops: &mut O,
    owner: O::Owner,
    format: u32,
    bytes: &[u8],
    retry_delay: Duration,
) -> Result<(), ClipboardError> {
    let mem = ops.alloc_mem(bytes)?;
    if let Err(err) = open_clipboard_with_retry(ops, owner, retry_delay) {
        ops.free_mem(mem);
        return Err(err);
    }

    let commit_res = if let Err(code) = ops.empty_clipboard() {
        Err(ClipboardError::EmptyFailed { code })
    } else if let Err(code) = ops.set_clipboard_data(format, mem) {
        Err(ClipboardError::SetDataFailed { code })
    } else {
        Ok(())
    };

    if commit_res.is_err() {
        ops.free_mem(mem);
    }
    ops.close_clipboard();
    commit_res
}

fn open_clipboard_with_retry<O: ClipboardSessionOps>(
    ops: &mut O,
    owner: O::Owner,
    retry_delay: Duration,
) -> Result<(), ClipboardError> {
    let mut last_code = 0u32;
    for attempt in 0..OPEN_RETRIES {
        match ops.open_clipboard(owner) {
            Ok(()) => return Ok(()),
            Err(code) => last_code = code,
        }
        if attempt + 1 < OPEN_RETRIES && !retry_delay.is_zero() {
            thread::sleep(retry_delay);
        }
    }
    Err(ClipboardError::OpenFailed { code: last_code })
}

/// Production Windows clipboard writer using Win32 `OpenClipboard` + `SetClipboardData`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboard;

impl ClipboardWriter for SystemClipboard {
    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        let bytes = encode_cf_unicodetext(text)?;
        #[cfg(windows)]
        {
            win32::write_clipboard_format(
                u32::from(windows_sys::Win32::System::Ole::CF_UNICODETEXT),
                &bytes,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = bytes;
            Err(ClipboardError::UnsupportedPlatform)
        }
    }

    fn write_files(&self, paths: &[PathBuf]) -> Result<(), ClipboardError> {
        let bytes = encode_cf_hdrop(paths)?;
        #[cfg(windows)]
        {
            win32::write_clipboard_format(
                u32::from(windows_sys::Win32::System::Ole::CF_HDROP),
                &bytes,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = bytes;
            Err(ClipboardError::UnsupportedPlatform)
        }
    }
}

#[cfg(windows)]
mod win32 {
    use std::ptr;

    use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, HGLOBAL, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE,
    };

    use super::{
        ClipboardError, ClipboardSessionOps, DROPFILES_HEADER_SIZE, OPEN_RETRY_DELAY,
        write_clipboard_with_ops,
    };

    // Compile-time check that our serialized header length matches Win32 `DROPFILES`.
    const _: () =
        assert!(size_of::<windows_sys::Win32::UI::Shell::DROPFILES>() == DROPFILES_HEADER_SIZE);

    /// UTF-16LE `"STATIC\0"` built-in Win32 class used for message-only clipboard owner windows.
    const STATIC_CLASS: [u16; 7] = [
        b'S' as u16,
        b'T' as u16,
        b'A' as u16,
        b'T' as u16,
        b'I' as u16,
        b'C' as u16,
        0,
    ];

    /// RAII guard unlocking a locked `HGLOBAL` before returning or freeing.
    struct GlobalLockGuard {
        handle: HGLOBAL,
        ptr: *mut u8,
    }

    impl GlobalLockGuard {
        fn lock(handle: HGLOBAL) -> Result<Self, ClipboardError> {
            // SAFETY: `handle` is a valid non-null `GMEM_MOVEABLE` allocation from `GlobalAlloc`.
            let locked = unsafe { GlobalLock(handle) };
            if locked.is_null() {
                return Err(ClipboardError::LockFailed);
            }
            Ok(Self {
                handle,
                ptr: locked.cast::<u8>(),
            })
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: Matches the exact successful `GlobalLock` in `GlobalLockGuard::lock`.
            unsafe {
                let _ = GlobalUnlock(self.handle);
            }
        }
    }

    fn copy_into_hglobal(handle: HGLOBAL, bytes: &[u8]) -> Result<(), ClipboardError> {
        let lock = GlobalLockGuard::lock(handle)?;
        // SAFETY: `lock.ptr` points to a writable buffer of `bytes.len()` bytes
        // disjoint from `bytes`; unlocked when `lock` drops on function exit.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), lock.ptr, bytes.len());
        }
        Ok(())
    }

    struct Win32ClipboardOps;

    impl ClipboardSessionOps for Win32ClipboardOps {
        type Owner = HWND;
        type Mem = HGLOBAL;

        fn create_owner(&mut self) -> Result<HWND, u32> {
            // SAFETY: Creates a thread-owned message-only window (`HWND_MESSAGE`) using the
            // built-in `STATIC` class so `OpenClipboard` + `EmptyClipboard` establish a valid
            // non-null clipboard owner as required by `SetClipboardData`.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    STATIC_CLASS.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: Reading thread-local Win32 error code has no preconditions.
                return Err(unsafe { GetLastError() });
            }
            Ok(hwnd)
        }

        fn destroy_owner(&mut self, owner: HWND) {
            if !owner.is_null() {
                // SAFETY: `owner` was created on this thread by `create_owner` and clipboard is closed.
                unsafe {
                    let _ = DestroyWindow(owner);
                }
            }
        }

        fn is_valid_owner(&self, owner: HWND) -> bool {
            !owner.is_null()
        }

        fn alloc_mem(&mut self, bytes: &[u8]) -> Result<HGLOBAL, ClipboardError> {
            // SAFETY: `GlobalAlloc(GMEM_MOVEABLE, len)` returns a non-null handle or null on OOM.
            let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
            if handle.is_null() {
                return Err(ClipboardError::AllocationFailed);
            }
            if let Err(err) = copy_into_hglobal(handle, bytes) {
                self.free_mem(handle);
                return Err(err);
            }
            Ok(handle)
        }

        fn free_mem(&mut self, mem: HGLOBAL) {
            if !mem.is_null() {
                // SAFETY: `mem` was allocated by `GlobalAlloc`, is unlocked, and was not transferred.
                unsafe {
                    let _ = GlobalFree(mem);
                }
            }
        }

        fn open_clipboard(&mut self, owner: HWND) -> Result<(), u32> {
            // SAFETY: `owner` is a live, non-null message-only window created on this thread.
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(());
            }
            // SAFETY: Reading thread-local Win32 error code has no preconditions.
            Err(unsafe { GetLastError() })
        }

        fn close_clipboard(&mut self) {
            // SAFETY: Paired 1:1 with a successful `OpenClipboard` call.
            unsafe {
                let _ = CloseClipboard();
            }
        }

        fn empty_clipboard(&mut self) -> Result<(), u32> {
            // SAFETY: Clipboard is open with a valid non-null owner window.
            if unsafe { EmptyClipboard() } != 0 {
                return Ok(());
            }
            // SAFETY: Reading thread-local Win32 error code has no preconditions.
            Err(unsafe { GetLastError() })
        }

        fn set_clipboard_data(&mut self, format: u32, mem: HGLOBAL) -> Result<(), u32> {
            // SAFETY: Clipboard is open and owned by our non-null message-only window;
            // `mem` is an unlocked `GMEM_MOVEABLE` handle transferred to Windows on non-null return.
            if !unsafe { SetClipboardData(format, mem) }.is_null() {
                return Ok(());
            }
            // SAFETY: Reading thread-local Win32 error code has no preconditions.
            Err(unsafe { GetLastError() })
        }
    }

    pub(super) fn write_clipboard_format(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
        let mut ops = Win32ClipboardOps;
        write_clipboard_with_ops(&mut ops, format, bytes, OPEN_RETRY_DELAY)
    }
}
