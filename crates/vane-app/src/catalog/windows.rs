//! Open top-level window snapshotting, handle-recycling protection, and focus switching.
//!
//! Snapshots visible, non-cloaked top-level windows off the UI thread, records each
//! window's `(HWND, PID, process start time, process image)` identity, revalidates that
//! identity live on switch so a recycled HWND can never activate another process, restores
//! minimized windows before focusing, and reuses `crate::host::focus::activate_window`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use vane_core::query::{TargetId, WindowId, WindowTarget};
use vane_core::rank::{Candidate, Item, Kind, Section, Target, rank_candidates};

use super::{BackgroundSnapshot, lock_unpoisoned};
use crate::host::focus::FocusError;

/// Upper bound on top-level windows captured per snapshot pass.
pub const MAX_OPEN_WINDOWS: usize = 512;

/// Typed error returned when switching to a snapshotted open window fails or is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SwitchError {
    /// Window handle was zero, invalid, or closed before activation.
    #[error("window {hwnd:?} is closed or no longer valid")]
    WindowClosed {
        /// Handle of the closed window.
        hwnd: WindowId,
    },
    /// Handle was recycled by a different process or restarted process instance.
    #[error(
        "window {hwnd:?} identity changed (expected pid {expected_pid}, found pid {actual_pid})"
    )]
    IdentityMismatch {
        /// Handle whose identity no longer matches the snapshot.
        hwnd: WindowId,
        /// Owning PID captured when the snapshot was taken.
        expected_pid: u32,
        /// Current live owning PID of the handle.
        actual_pid: u32,
    },
    /// Target identifier was not found in the active window snapshot.
    #[error("window target is no longer present in snapshot: {0}")]
    UnknownTarget(TargetId),
    /// Window snapshot lifetime token expired (window closed or handle was recycled across refresh).
    #[error("window {hwnd:?} lifetime token expired or was invalidated")]
    ExpiredToken {
        /// Handle whose snapshot lifetime token is no longer active.
        hwnd: WindowId,
    },
    /// Restoring a minimized window before focus activation failed.
    #[error("failed to restore minimized window {hwnd:?}")]
    RestoreFailed {
        /// Handle of the window that could not be restored.
        hwnd: WindowId,
    },
    /// Foreground activation failed or was denied by the OS / UIPI.
    #[error(transparent)]
    Focus(#[from] FocusError),
}

/// Stable process and handle identity recorded when snapshotting an open window.
///
/// Revalidated live before switching so stale selections never activate a recycled HWND.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowIdentity {
    /// Native top-level window handle (`HWND`).
    pub hwnd: WindowId,
    /// Owning OS process identifier.
    pub pid: u32,
    /// Process creation timestamp (100-ns ticks from `GetProcessTimes`), if readable.
    pub process_start_ticks: Option<u64>,
    /// Normalized lowercase full executable image path, if readable.
    pub process_image: Option<String>,
}

impl WindowIdentity {
    /// Fail-closed verification that `live` still represents this exact window owner.
    #[must_use]
    pub fn matches_live(&self, live: &LiveWindowState) -> bool {
        if self.hwnd.0 == 0 || self.pid == 0 || live.pid == 0 {
            return false;
        }
        live.pid == self.pid
            && live.process_start_ticks == self.process_start_ticks
            && live.process_image == self.process_image
    }
}

/// One switchable top-level window captured by the background snapshot worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWindow {
    /// Revalidatable handle and process identity.
    pub identity: WindowIdentity,
    /// Visible window title.
    pub title: String,
    /// Owning application display name (executable stem).
    pub app_name: String,
}

impl OpenWindow {
    /// Stable [`TargetId`] for this open window row.
    #[must_use]
    pub fn id(&self) -> TargetId {
        TargetId::for_window(self.identity.hwnd)
    }

    /// Convert this open window into a [`WindowTarget`] carrying full identity and lifetime `token`.
    #[must_use]
    pub fn to_window_target(&self, token: u64) -> WindowTarget {
        WindowTarget {
            hwnd: self.identity.hwnd,
            pid: self.identity.pid,
            process_start_ticks: self.identity.process_start_ticks,
            process_image: self.identity.process_image.clone(),
            token,
        }
    }

    /// Convert this open window into a rankable `vane_core::rank::Candidate` bound to `token`.
    #[must_use]
    pub fn to_candidate_with_token(&self, token: u64) -> Candidate {
        Candidate {
            id: self.id(),
            section: Section::Windows,
            kind: Kind::Window,
            title: self.title.clone(),
            detail: self.app_name.clone(),
            keywords: self.app_name.clone(),
            badge: "Window".to_owned(),
            target: Target::Window(self.to_window_target(token)),
        }
    }

    /// Convert this open window into a rankable `vane_core::rank::Candidate` (untracked token `0`).
    #[must_use]
    pub fn to_candidate(&self) -> Candidate {
        self.to_candidate_with_token(0)
    }
}

/// Live OS properties queried immediately before restoring and focusing a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveWindowState {
    /// Current owning OS process identifier.
    pub pid: u32,
    /// Current process creation timestamp (100-ns ticks), if readable.
    pub process_start_ticks: Option<u64>,
    /// Current normalized lowercase executable image path, if readable.
    pub process_image: Option<String>,
    /// `true` when the window is currently minimized (`IsIconic`).
    pub minimized: bool,
}

/// Platform capability boundary for snapshotting and focusing open windows.
pub trait WindowBackend: Send + Sync + 'static {
    /// Snapshot visible, non-cloaked, non-tool top-level windows excluding `exclude_pid`.
    fn enumerate_windows(&self, exclude_pid: u32) -> Vec<OpenWindow>;

    /// Query live identity and minimized state for `hwnd`; returns `None` if closed/invalid.
    fn inspect_window(&self, hwnd: WindowId) -> Option<LiveWindowState>;

    /// Restore a minimized window (`ShowWindow(SW_RESTORE)`) before focus activation.
    fn restore_minimized(&self, hwnd: WindowId) -> Result<(), SwitchError>;

    /// Bring a validated, restored window to foreground focus via `host::focus::activate_window`.
    fn activate_window(&self, hwnd: WindowId) -> Result<(), FocusError>;
}

/// Revalidate `target` live, restore if minimized, and activate foreground focus.
///
/// Rejects closed handles and recycled HWNDs whose PID or process identity changed without
/// calling restore or focus activation, and propagates [`FocusError`] cleanly on denial.
pub fn switch_window(
    target: &WindowIdentity,
    backend: &dyn WindowBackend,
) -> Result<(), SwitchError> {
    let live = verify_live_identity(target, backend)?;
    if live.minimized {
        backend.restore_minimized(target.hwnd)?;
        let _ = verify_live_identity(target, backend)?;
    }
    backend
        .activate_window(target.hwnd)
        .map_err(SwitchError::Focus)
}

fn verify_live_identity(
    target: &WindowIdentity,
    backend: &dyn WindowBackend,
) -> Result<LiveWindowState, SwitchError> {
    if target.hwnd.0 == 0 || target.pid == 0 {
        return Err(SwitchError::WindowClosed { hwnd: target.hwnd });
    }
    let Some(live) = backend.inspect_window(target.hwnd) else {
        return Err(SwitchError::WindowClosed { hwnd: target.hwnd });
    };
    if !target.matches_live(&live) {
        return Err(SwitchError::IdentityMismatch {
            hwnd: target.hwnd,
            expected_pid: target.pid,
            actual_pid: live.pid,
        });
    }
    Ok(live)
}

/// Production OS window backend backed by Win32 `EnumWindows`, DWM cloak checks, and `host::focus`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWindowBackend;

impl WindowBackend for SystemWindowBackend {
    fn enumerate_windows(&self, exclude_pid: u32) -> Vec<OpenWindow> {
        #[cfg(windows)]
        {
            win32::enumerate_top_level(exclude_pid)
        }
        #[cfg(not(windows))]
        {
            let _ = exclude_pid;
            Vec::new()
        }
    }

    fn inspect_window(&self, hwnd: WindowId) -> Option<LiveWindowState> {
        #[cfg(windows)]
        {
            win32::inspect_live(hwnd)
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            None
        }
    }

    fn restore_minimized(&self, hwnd: WindowId) -> Result<(), SwitchError> {
        #[cfg(windows)]
        {
            win32::restore_iconic(hwnd)
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            Err(SwitchError::Focus(FocusError::UnsupportedPlatform))
        }
    }

    fn activate_window(&self, hwnd: WindowId) -> Result<(), FocusError> {
        let raw = usize::try_from(hwnd.0).map_err(|_| FocusError::InvalidWindow)?;
        crate::host::focus::activate_window(raw)
    }
}

#[derive(Debug, Clone)]
struct TrackedWindow {
    window: OpenWindow,
    token: u64,
}

#[derive(Default)]
struct WindowTokenTable {
    next_token: u64,
    by_identity: HashMap<WindowIdentity, u64>,
    by_token: HashMap<u64, WindowIdentity>,
}

impl WindowTokenTable {
    fn refresh(&mut self, windows: Vec<OpenWindow>) -> Vec<TrackedWindow> {
        let mut next_by_identity = HashMap::with_capacity(windows.len());
        let mut next_by_token = HashMap::with_capacity(windows.len());
        let mut tracked = Vec::with_capacity(windows.len());
        for window in windows {
            let token = match self.by_identity.get(&window.identity).copied() {
                Some(existing) => existing,
                None => {
                    self.next_token = self.next_token.saturating_add(1).max(1);
                    self.next_token
                }
            };
            next_by_identity.insert(window.identity.clone(), token);
            next_by_token.insert(token, window.identity.clone());
            tracked.push(TrackedWindow { window, token });
        }
        self.by_identity = next_by_identity;
        self.by_token = next_by_token;
        tracked
    }

    fn verify_token(&self, target: &WindowTarget) -> Option<WindowIdentity> {
        if target.token == 0 {
            return None;
        }
        let expected = self.by_token.get(&target.token)?;
        let matches = expected.hwnd == target.hwnd
            && expected.pid == target.pid
            && expected.process_start_ticks == target.process_start_ticks
            && expected.process_image == target.process_image;
        matches.then(|| expected.clone())
    }
}

/// Background-cached open-window catalog snapshotting top-level HWNDs outside the UI thread.
pub struct WindowCatalog {
    backend: Arc<dyn WindowBackend>,
    excluded_hwnds: Arc<Mutex<HashSet<WindowId>>>,
    tokens: Arc<Mutex<WindowTokenTable>>,
    cache: BackgroundSnapshot<TrackedWindow>,
}

impl WindowCatalog {
    /// Start an open-window catalog backed by [`SystemWindowBackend`], omitting Vane's own PID.
    pub fn new() -> io::Result<Self> {
        Self::with_backend(Arc::new(SystemWindowBackend), std::process::id())
    }

    /// Start an open-window catalog backed by a custom [`WindowBackend`] on a worker thread.
    pub fn with_backend(backend: Arc<dyn WindowBackend>, exclude_pid: u32) -> io::Result<Self> {
        let excluded_hwnds = Arc::new(Mutex::new(HashSet::new()));
        let tokens = Arc::new(Mutex::new(WindowTokenTable::default()));
        let worker_backend = Arc::clone(&backend);
        let worker_excluded = Arc::clone(&excluded_hwnds);
        let worker_tokens = Arc::clone(&tokens);
        let cache = BackgroundSnapshot::spawn("vane-windows-snap", move || {
            let excluded = lock_unpoisoned(&worker_excluded).clone();
            let raw = collect_filtered_windows(worker_backend.as_ref(), exclude_pid, &excluded);
            lock_unpoisoned(&worker_tokens).refresh(raw)
        })?;
        Ok(Self {
            backend,
            excluded_hwnds,
            tokens,
            cache,
        })
    }

    /// Register an additional window handle (such as Vane's own window) to omit from snapshots.
    pub fn exclude_window(&self, hwnd: WindowId) {
        if hwnd.0 != 0 {
            lock_unpoisoned(&self.excluded_hwnds).insert(hwnd);
        }
    }

    /// Wake the background snapshot worker without blocking the UI thread.
    pub fn request_refresh(&self) {
        self.cache.request_refresh();
    }

    /// Register a non-blocking callback invoked on the worker thread after each published snapshot.
    pub fn set_refresh_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.cache.set_publish_listener(listener);
    }

    /// Trigger a snapshot refresh and wait up to `timeout` for the new snapshot to publish.
    pub fn refresh_blocking(&self, timeout: Duration) -> bool {
        self.cache.refresh_blocking(timeout)
    }

    /// Clone the latest cached window snapshot in O(1) time without touching Win32.
    #[must_use]
    pub fn snapshot(&self) -> Arc<[OpenWindow]> {
        let tracked = self.cache.snapshot();
        tracked.iter().map(|entry| entry.window.clone()).collect()
    }

    /// Build rankable `Candidate` rows carrying live snapshot identities and lifetime tokens.
    #[must_use]
    pub fn candidates(&self) -> Vec<Candidate> {
        self.cache
            .snapshot()
            .iter()
            .map(|entry| entry.window.to_candidate_with_token(entry.token))
            .collect()
    }

    /// Rank cached open windows against `term`, returning at most `limit` rows.
    #[must_use]
    pub fn find(&self, term: &str, limit: usize) -> Vec<Item> {
        let candidates = self.candidates();
        rank_candidates(term, &candidates, &[], limit).windows
    }

    /// Look up one snapshotted open window by its stable [`TargetId`].
    #[must_use]
    pub fn lookup(&self, id: &TargetId) -> Option<OpenWindow> {
        self.cache
            .snapshot()
            .iter()
            .find(|entry| entry.window.id() == *id)
            .map(|entry| entry.window.clone())
    }

    /// Look up the live [`WindowTarget`] (with identity + lifetime token) for `id`.
    #[must_use]
    pub fn lookup_target(&self, id: &TargetId) -> Option<WindowTarget> {
        self.cache
            .snapshot()
            .iter()
            .find(|entry| entry.window.id() == *id)
            .map(|entry| entry.window.to_window_target(entry.token))
    }

    /// Validate `target`'s lifetime token and full identity, revalidate live OS state, and switch focus.
    ///
    /// Rejects expired/revoked tokens (including HWNDs recycled across a catalog refresh) and
    /// live identity mismatches before calling restore or foreground activation.
    pub fn switch_target(&self, target: &WindowTarget) -> Result<(), SwitchError> {
        if target.hwnd.0 == 0 || target.pid == 0 {
            return Err(SwitchError::WindowClosed { hwnd: target.hwnd });
        }
        let Some(identity) = lock_unpoisoned(&self.tokens).verify_token(target) else {
            return Err(SwitchError::ExpiredToken { hwnd: target.hwnd });
        };
        self.switch_identity(&identity)
    }

    /// Look up `id` in the active snapshot, revalidate live identity, and switch focus to it.
    pub fn switch_by_id(&self, id: &TargetId) -> Result<(), SwitchError> {
        let Some(entry) = self.lookup(id) else {
            return Err(SwitchError::UnknownTarget(id.clone()));
        };
        self.switch_identity(&entry.identity)
    }

    /// Revalidate `identity` live, restore if minimized, and switch foreground focus to it.
    pub fn switch_identity(&self, identity: &WindowIdentity) -> Result<(), SwitchError> {
        switch_window(identity, self.backend.as_ref())
    }
}

fn collect_filtered_windows(
    backend: &dyn WindowBackend,
    exclude_pid: u32,
    excluded_hwnds: &HashSet<WindowId>,
) -> Vec<OpenWindow> {
    let mut windows: Vec<OpenWindow> = backend
        .enumerate_windows(exclude_pid)
        .into_iter()
        .filter(|win| {
            win.identity.hwnd.0 != 0
                && win.identity.pid != exclude_pid
                && !excluded_hwnds.contains(&win.identity.hwnd)
                && !win.title.trim().is_empty()
        })
        .take(MAX_OPEN_WINDOWS)
        .collect();
    windows.sort_by(|a, b| {
        a.title
            .to_ascii_lowercase()
            .cmp(&b.title.to_ascii_lowercase())
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.identity.hwnd.cmp(&b.identity.hwnd))
    });
    windows
}

#[cfg(windows)]
mod win32 {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use vane_core::query::WindowId;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SW_RESTORE, ShowWindow,
        WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };
    use windows_sys::core::BOOL;

    use super::{LiveWindowState, MAX_OPEN_WINDOWS, OpenWindow, SwitchError, WindowIdentity};

    const TITLE_BUFFER_CHARS: usize = 512;
    const IMAGE_BUFFER_CHARS: usize = 1_024;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Handle came from `OpenProcess` and is closed exactly once.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct ProcessMeta {
        start_ticks: Option<u64>,
        image: Option<String>,
        app_name: String,
    }

    unsafe extern "system" fn collect_hwnd(window: HWND, state: LPARAM) -> BOOL {
        // SAFETY: `state` points to the `Vec<(HWND, u32)>` owned by `enumerate_top_level`.
        let found = unsafe { &mut *(state as *mut Vec<(HWND, u32)>) };
        if found.len() >= MAX_OPEN_WINDOWS {
            return 0;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid aligned `u32` out-pointer.
        unsafe {
            let _ = GetWindowThreadProcessId(window, &raw mut pid);
        }
        found.push((window, pid));
        1
    }

    pub(super) fn enumerate_top_level(exclude_pid: u32) -> Vec<OpenWindow> {
        let mut found: Vec<(HWND, u32)> = Vec::new();
        // SAFETY: `collect_hwnd` runs synchronously during `EnumWindows` and borrows `found`.
        unsafe {
            let _ = EnumWindows(Some(collect_hwnd), (&raw mut found) as LPARAM);
        }
        found
            .into_iter()
            .filter(|&(hwnd, pid)| pid != 0 && pid != exclude_pid && is_switchable(hwnd))
            .filter_map(|(hwnd, pid)| build_open_window(hwnd, pid))
            .collect()
    }

    pub(super) fn inspect_live(hwnd: WindowId) -> Option<LiveWindowState> {
        let raw_usize = usize::try_from(hwnd.0).ok()?;
        if raw_usize == 0 {
            return None;
        }
        let raw = raw_usize as HWND;
        // SAFETY: `IsWindow` safely validates any integer handle without dereferencing.
        if unsafe { IsWindow(raw) } == 0 {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: `raw` is a live window and `pid` is a valid out-pointer.
        unsafe {
            let _ = GetWindowThreadProcessId(raw, &raw mut pid);
        }
        if pid == 0 {
            return None;
        }
        let meta = query_process_meta(pid);
        // SAFETY: `raw` was verified live above; `IsIconic` only reads minimized state.
        let minimized = unsafe { IsIconic(raw) } != 0;
        Some(LiveWindowState {
            pid,
            process_start_ticks: meta.start_ticks,
            process_image: meta.image,
            minimized,
        })
    }

    pub(super) fn restore_iconic(hwnd: WindowId) -> Result<(), SwitchError> {
        let raw_usize = usize::try_from(hwnd.0).map_err(|_| SwitchError::WindowClosed { hwnd })?;
        if raw_usize == 0 {
            return Err(SwitchError::WindowClosed { hwnd });
        }
        let raw = raw_usize as HWND;
        // SAFETY: `IsWindow` safely checks whether `raw` is still a live window.
        if unsafe { IsWindow(raw) } == 0 {
            return Err(SwitchError::WindowClosed { hwnd });
        }
        // SAFETY: `raw` was verified live; `ShowWindow(SW_RESTORE)` restores a minimized window.
        unsafe {
            let _ = ShowWindow(raw, SW_RESTORE);
        }
        Ok(())
    }

    fn build_open_window(hwnd: HWND, pid: u32) -> Option<OpenWindow> {
        let title = window_title(hwnd);
        if title.is_empty() {
            return None;
        }
        let meta = query_process_meta(pid);
        Some(OpenWindow {
            identity: WindowIdentity {
                hwnd: WindowId(hwnd as usize as u64),
                pid,
                process_start_ticks: meta.start_ticks,
                process_image: meta.image,
            },
            title,
            app_name: meta.app_name,
        })
    }

    fn is_switchable(hwnd: HWND) -> bool {
        // SAFETY: Read-only Win32 queries on an enumerated top-level window handle.
        let (visible, owner, ex_style) = unsafe {
            (
                IsWindowVisible(hwnd) != 0,
                GetWindow(hwnd, GW_OWNER),
                GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
            )
        };
        let ex_bits = ex_style as usize as u32;
        let is_tool = (ex_bits & WS_EX_TOOLWINDOW) != 0;
        let unowned_or_app = owner.is_null() || (ex_bits & WS_EX_APPWINDOW) != 0;
        visible && !is_tool && unowned_or_app && !is_cloaked(hwnd)
    }

    fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked = 0u32;
        // SAFETY: `cloaked` is a valid writable `u32` and its exact byte size is passed.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast::<c_void>(),
                u32::try_from(size_of::<u32>()).unwrap_or(4),
            )
        };
        hr >= 0 && cloaked != 0
    }

    fn window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; TITLE_BUFFER_CHARS];
        // SAFETY: `buf` is writable for `TITLE_BUFFER_CHARS` UTF-16 units.
        let written = unsafe {
            GetWindowTextW(
                hwnd,
                buf.as_mut_ptr(),
                i32::try_from(TITLE_BUFFER_CHARS).unwrap_or(512),
            )
        };
        let len = usize::try_from(written)
            .unwrap_or(0)
            .min(TITLE_BUFFER_CHARS);
        String::from_utf16_lossy(&buf[..len]).trim().to_owned()
    }

    fn query_process_meta(pid: u32) -> ProcessMeta {
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` returns null on failure.
        let raw_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw_handle.is_null() {
            return ProcessMeta {
                start_ticks: None,
                image: None,
                app_name: String::new(),
            };
        }
        let handle = OwnedHandle(raw_handle);
        let start_ticks = query_process_start_ticks(handle.0);
        let (image, app_name) = query_process_image(handle.0);
        ProcessMeta {
            start_ticks,
            image,
            app_name,
        }
    }

    fn query_process_start_ticks(handle: HANDLE) -> Option<u64> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: `handle` is open and all four `FILETIME` out-pointers are valid.
        let ok = unsafe {
            GetProcessTimes(
                handle,
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
    }

    fn query_process_image(handle: HANDLE) -> (Option<String>, String) {
        let mut buf = [0u16; IMAGE_BUFFER_CHARS];
        let mut len = u32::try_from(IMAGE_BUFFER_CHARS).unwrap_or(1_024);
        // SAFETY: `handle` is open and `buf` has capacity `len` UTF-16 code units.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len) };
        if ok == 0 {
            return (None, String::new());
        }
        let count = usize::try_from(len).unwrap_or(0).min(IMAGE_BUFFER_CHARS);
        let path = PathBuf::from(OsString::from_wide(&buf[..count]));
        let app_name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let normalized = path
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        (Some(normalized), app_name)
    }
}
