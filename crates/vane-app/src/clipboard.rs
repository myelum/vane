//! Minimal audited clipboard writer for `CF_HDROP` file drops and `CF_UNICODETEXT`.
//!
//! Encodes Win32 `DROPFILES` buffers (`pFiles = 20`, `fWide = 1`, NUL-separated UTF-16LE paths
//! with double-NUL terminator) and UTF-16LE text payloads without external shell crates.
//! Every Win32 clipboard and global memory handle is managed by an RAII guard that transfers
//! `HGLOBAL` ownership to Windows strictly upon `SetClipboardData` success.

use std::path::{Path, PathBuf};

use thiserror::Error;

/// Exact byte length of the Win32 `DROPFILES` header (`pFiles: u32, pt: POINT, fNC: BOOL, fWide: BOOL`).
pub const DROPFILES_HEADER_SIZE: usize = 20;

/// Upper bound on encoded clipboard payloads (16 MiB) to prevent runaway allocations.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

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
/// Layout:
/// - Bytes `0..4`: `pFiles = 20` (`u32` LE)
/// - Bytes `4..8`: `pt.x = 0` (`i32` LE)
/// - Bytes `8..12`: `pt.y = 0` (`i32` LE)
/// - Bytes `12..16`: `fNC = 0` (`i32` LE)
/// - Bytes `16..20`: `fWide = 1` (`i32` LE)
/// - Bytes `20..`: UTF-16LE code units for each path followed by `0x0000`, ending with a second `0x0000`.
pub fn encode_cf_hdrop(paths: &[PathBuf]) -> Result<Vec<u8>, ClipboardError> {
    if paths.is_empty() {
        return Err(ClipboardError::EmptyFileList);
    }

    let mut units: Vec<u16> = Vec::new();
    for path in paths {
        let encoded = encode_path_utf16(path)?;
        let next_units = units
            .len()
            .checked_add(encoded.len())
            .and_then(|n| n.checked_add(1))
            .ok_or(ClipboardError::PayloadTooLarge)?;
        let projected_bytes = next_units
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .and_then(|n| n.checked_add(DROPFILES_HEADER_SIZE))
            .ok_or(ClipboardError::PayloadTooLarge)?;
        if projected_bytes > MAX_CLIPBOARD_BYTES {
            return Err(ClipboardError::PayloadTooLarge);
        }
        units.extend_from_slice(&encoded);
        units.push(0);
    }
    // Final NUL produces the double-NUL terminator required by CF_HDROP.
    units.push(0);

    let total_bytes = DROPFILES_HEADER_SIZE + units.len() * 2;
    let mut out = Vec::with_capacity(total_bytes);
    let header_size_u32 =
        u32::try_from(DROPFILES_HEADER_SIZE).map_err(|_| ClipboardError::PayloadTooLarge)?;
    out.extend_from_slice(&header_size_u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(out)
}

/// Encode `text` into a NUL-terminated UTF-16LE buffer suitable for `CF_UNICODETEXT`.
pub fn encode_cf_unicodetext(text: &str) -> Result<Vec<u8>, ClipboardError> {
    if text.contains('\0') {
        return Err(ClipboardError::InvalidText);
    }
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = units
        .len()
        .checked_mul(2)
        .ok_or(ClipboardError::PayloadTooLarge)?;
    if byte_len > MAX_CLIPBOARD_BYTES {
        return Err(ClipboardError::PayloadTooLarge);
    }
    let mut out = Vec::with_capacity(byte_len);
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(out)
}

fn encode_path_utf16(path: &Path) -> Result<Vec<u16>, ClipboardError> {
    if path.as_os_str().is_empty() {
        return Err(ClipboardError::InvalidPath(path.to_path_buf()));
    }
    #[cfg(windows)]
    let units: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().collect()
    };
    #[cfg(not(windows))]
    let units: Vec<u16> = path.to_string_lossy().encode_utf16().collect();

    if units.is_empty() || units.contains(&0) {
        return Err(ClipboardError::InvalidPath(path.to_path_buf()));
    }
    Ok(units)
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
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, HGLOBAL};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    use super::{ClipboardError, DROPFILES_HEADER_SIZE};

    const OPEN_RETRIES: usize = 5;
    const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

    // Compile-time check that our serialized header length matches Win32 `DROPFILES`.
    const _: () =
        assert!(size_of::<windows_sys::Win32::UI::Shell::DROPFILES>() == DROPFILES_HEADER_SIZE);

    /// RAII guard closing the Windows clipboard on every exit path.
    struct ClipboardGuard;

    fn try_open_clipboard() -> Result<(), u32> {
        // SAFETY: Passing a null HWND associates the open clipboard with the current task
        // without requiring an owner window; balanced by `CloseClipboard` in `Drop`.
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return Ok(());
        }
        // SAFETY: Reading the thread-local Win32 error code has no preconditions.
        Err(unsafe { GetLastError() })
    }

    fn open_clipboard_with_retry() -> Result<ClipboardGuard, ClipboardError> {
        let mut last_code = 0u32;
        for attempt in 0..OPEN_RETRIES {
            match try_open_clipboard() {
                Ok(()) => return Ok(ClipboardGuard),
                Err(code) => last_code = code,
            }
            if attempt + 1 < OPEN_RETRIES {
                thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        Err(ClipboardError::OpenFailed { code: last_code })
    }

    impl ClipboardGuard {
        fn open() -> Result<Self, ClipboardError> {
            open_clipboard_with_retry()
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: `ClipboardGuard` is only constructed after a successful `OpenClipboard`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// RAII guard unlocking a locked `HGLOBAL` before `SetClipboardData` or `GlobalFree`.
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

    /// Owned `GMEM_MOVEABLE` global memory handle freed on drop unless handed to Windows.
    struct OwnedGlobalMem(HGLOBAL);

    impl OwnedGlobalMem {
        fn from_bytes(bytes: &[u8]) -> Result<Self, ClipboardError> {
            // SAFETY: `GlobalAlloc(GMEM_MOVEABLE, len)` returns a non-null handle or null on OOM.
            let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
            if handle.is_null() {
                return Err(ClipboardError::AllocationFailed);
            }
            let owned = Self(handle);
            {
                let lock = GlobalLockGuard::lock(owned.0)?;
                // SAFETY: `lock.ptr` points to a writable buffer of at least `bytes.len()` bytes
                // that does not alias `bytes`, and `lock` unlocks before leaving this block.
                unsafe {
                    ptr::copy_nonoverlapping(bytes.as_ptr(), lock.ptr, bytes.len());
                }
            }
            Ok(owned)
        }

        fn commit_to_clipboard(mut self, format: u32) -> Result<(), ClipboardError> {
            // SAFETY: Clipboard is open and emptied by caller; `self.0` is an unlocked valid
            // `GMEM_MOVEABLE` handle. On non-null return, Windows takes ownership of `self.0`
            // and we clear `self.0` immediately so `Drop` will never double-free it.
            let committed = unsafe { SetClipboardData(format, self.0) };
            if committed.is_null() {
                // SAFETY: Reading the thread-local Win32 error code has no preconditions.
                let code = unsafe { GetLastError() };
                return Err(ClipboardError::SetDataFailed { code });
            }
            self.0 = ptr::null_mut();
            Ok(())
        }
    }

    impl Drop for OwnedGlobalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `GlobalAlloc`, is unlocked, and was NOT
                // transferred to Windows via a successful `SetClipboardData`.
                unsafe {
                    let _ = GlobalFree(self.0);
                }
            }
        }
    }

    pub(super) fn write_clipboard_format(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
        let mem = OwnedGlobalMem::from_bytes(bytes)?;
        let _clipboard = ClipboardGuard::open()?;
        // SAFETY: Clipboard is held open by `_clipboard`.
        if unsafe { EmptyClipboard() } == 0 {
            // SAFETY: Reading the thread-local Win32 error code has no preconditions.
            let code = unsafe { GetLastError() };
            return Err(ClipboardError::EmptyFailed { code });
        }
        mem.commit_to_clipboard(format)
    }
}
