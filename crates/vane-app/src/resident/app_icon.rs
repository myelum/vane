//! Vane application icon: lookup of the embedded resource and per-window assignment.
//!
//! `build.rs` embeds `assets/vane.ico` as icon group `1`, which Explorer and GPUI's window class
//! already use. This module adds explicit `WM_SETICON` (big and small, DPI-matched) for windows
//! created after startup and supplies the same icon to the tray. Without the embedded resource
//! every call degrades to the system default icon, never to an error.

/// Resource ordinal of the embedded application icon group (see `build/icon_res.rs`).
pub const APP_ICON_RESOURCE_ID: u16 = 1;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;

    use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HICON, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON,
        SendMessageW, WM_SETICON,
    };

    use super::APP_ICON_RESOURCE_ID;

    /// DPI Windows reports for 100% scaling; used when the window has no DPI yet.
    const BASELINE_DPI: u32 = 96;

    /// Load the embedded application icon at `edge` x `edge` pixels, or `None` when not embedded.
    ///
    /// The returned handle is process-shared (`LR_SHARED`) and must not be destroyed.
    #[must_use]
    pub fn load_app_icon(edge: i32) -> Option<HICON> {
        // SAFETY: A null module name returns the handle of the running executable.
        let module = unsafe { GetModuleHandleW(ptr::null()) };
        // MAKEINTRESOURCEW: an integer resource id smuggled through the name pointer.
        let name = ptr::without_provenance::<u16>(usize::from(APP_ICON_RESOURCE_ID));
        // SAFETY: `module` is this executable and `name` is an integer resource id, which
        // `LoadImageW` documents as valid; failure yields a null handle.
        let icon = unsafe { LoadImageW(module, name, IMAGE_ICON, edge, edge, LR_SHARED) };
        (!icon.is_null()).then_some(icon)
    }

    /// Assign the Vane icon to `hwnd` as both its large (taskbar, Alt+Tab) and small (caption) icon.
    ///
    /// Call on the thread that owns the window. A zero handle or missing resource is ignored.
    pub fn apply_window_icons(hwnd: usize) {
        if hwnd == 0 {
            return;
        }
        let hwnd = ptr::with_exposed_provenance_mut::<c_void>(hwnd);
        // SAFETY: `GetDpiForWindow` returns 0 for an invalid handle and has no other effect.
        let dpi = match unsafe { GetDpiForWindow(hwnd) } {
            0 => BASELINE_DPI,
            dpi => dpi,
        };
        for (slot, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
            // SAFETY: Pure metric query with a valid index and DPI.
            let edge = unsafe { GetSystemMetricsForDpi(metric, dpi) };
            if let Some(icon) = load_app_icon(edge) {
                // SAFETY: `WM_SETICON` copies nothing; the shared icon handle outlives the window.
                unsafe {
                    SendMessageW(hwnd, WM_SETICON, slot as WPARAM, icon.addr() as LPARAM);
                }
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{apply_window_icons, load_app_icon};

/// Icons are a Windows shell concept; other hosts keep their default window icon.
#[cfg(not(windows))]
pub fn apply_window_icons(_hwnd: usize) {}
