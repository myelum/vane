//! Audited Win32 foreground window activation routine for Vane.
//!
//! Self-contained and reusable for both resident launcher summon and open-window switching.
//! Performs strictly O(1) Win32 calls with zero file I/O, zero locks, and RAII cleanup of any
//! temporary thread input attachment.

use thiserror::Error;

/// Typed error returned when a window cannot be brought to the foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FocusError {
    /// Handle was zero or no longer refers to a live OS window.
    #[error("window handle is invalid or closed")]
    InvalidWindow,
    /// Operating system foreground lock or privilege boundary (UIPI) denied activation.
    #[error("operating system denied foreground activation")]
    ActivationDenied,
    /// Native Win32 focus activation is unavailable on this host platform.
    #[error("native Win32 foreground activation is unsupported on this platform")]
    UnsupportedPlatform,
}

/// Restore (if minimized) and bring a top-level native window handle to foreground focus.
///
/// Returns `Ok(())` only when the OS confirms `hwnd` is the active foreground window, or a
/// typed [`FocusError`] so callers never silently assume focus succeeded.
pub fn activate_window(hwnd: usize) -> Result<(), FocusError> {
    if hwnd == 0 {
        return Err(FocusError::InvalidWindow);
    }
    #[cfg(windows)]
    {
        activate_win32(hwnd)
    }
    #[cfg(not(windows))]
    {
        Err(FocusError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
mod win32 {
    use std::ptr;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
        SW_RESTORE, SetForegroundWindow, ShowWindow,
    };

    use super::FocusError;

    /// RAII guard detaching two Win32 thread input queues on every exit path.
    struct ThreadInputGuard {
        attach_id: u32,
        target_id: u32,
        attached: bool,
    }

    impl ThreadInputGuard {
        fn attach(attach_id: u32, target_id: u32) -> Self {
            if attach_id == 0 || target_id == 0 || attach_id == target_id {
                return Self {
                    attach_id,
                    target_id,
                    attached: false,
                };
            }
            // SAFETY: Both values are non-zero OS thread identifiers and differ. Windows
            // validates both IDs and returns 0 without mutating state if either thread exited
            // or belongs to an isolated privilege level.
            let ok = unsafe { AttachThreadInput(attach_id, target_id, 1) } != 0;
            Self {
                attach_id,
                target_id,
                attached: ok,
            }
        }
    }

    impl Drop for ThreadInputGuard {
        fn drop(&mut self) {
            if self.attached {
                // SAFETY: Detaches the exact thread pair attached by `ThreadInputGuard::attach`.
                unsafe {
                    let _ = AttachThreadInput(self.attach_id, self.target_id, 0);
                }
            }
        }
    }

    pub(super) fn activate_win32(raw_hwnd: usize) -> Result<(), FocusError> {
        let hwnd = raw_hwnd as HWND;

        // SAFETY: `IsWindow` safely validates any non-null integer handle without dereferencing.
        if unsafe { IsWindow(hwnd) } == 0 {
            return Err(FocusError::InvalidWindow);
        }

        // SAFETY: `hwnd` was validated as a live window above; `IsIconic` reads minimized state.
        if unsafe { IsIconic(hwnd) } != 0 {
            // SAFETY: `hwnd` is a validated live window; restoring an iconic window is safe and
            // required when reusing this routine for open-window switching.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }

        if try_direct_foreground(hwnd) {
            return Ok(());
        }

        // SAFETY: Querying foreground window and thread IDs reads OS state only.
        let (fg_tid, cur_tid, target_tid) = unsafe {
            let fg = GetForegroundWindow();
            let fg_tid = if fg.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, ptr::null_mut())
            };
            let cur_tid = GetCurrentThreadId();
            let target_tid = GetWindowThreadProcessId(hwnd, ptr::null_mut());
            (fg_tid, cur_tid, target_tid)
        };

        let _fg_guard = ThreadInputGuard::attach(cur_tid, fg_tid);
        let _target_guard = if target_tid != fg_tid {
            Some(ThreadInputGuard::attach(cur_tid, target_tid))
        } else {
            None
        };

        // SAFETY: `hwnd` is a validated top-level window handle; Windows enforces UIPI and
        // returns 0 if elevation boundaries disallow raising or focusing the target.
        unsafe {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }

        // Drop thread input guards before verifying final foreground ownership.
        drop(_target_guard);
        drop(_fg_guard);

        // SAFETY: `GetForegroundWindow` only reads the current foreground HWND.
        if unsafe { GetForegroundWindow() } == hwnd {
            Ok(())
        } else {
            Err(FocusError::ActivationDenied)
        }
    }

    fn try_direct_foreground(hwnd: HWND) -> bool {
        // SAFETY: `hwnd` was verified with `IsWindow`; both calls are read/focus Win32 APIs.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            GetForegroundWindow() == hwnd
        }
    }
}

#[cfg(windows)]
use win32::activate_win32;

#[cfg(test)]
mod tests {
    use super::{FocusError, activate_window};

    #[test]
    fn rejects_null_window_handle() {
        assert_eq!(activate_window(0), Err(FocusError::InvalidWindow));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_reports_unsupported_platform_for_nonzero_handle() {
        assert_eq!(activate_window(1234), Err(FocusError::UnsupportedPlatform));
    }
}
