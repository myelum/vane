//! Windows resident host implementation: global shortcut registration, DPI-aware monitor
//! lookup, DWM corner preference, OS accessibility probes, and non-blocking show/hide.
//!
//! # Global `Alt+Space` Behavior
//!
//! Calling `RegisterHotKey(null, id, MOD_ALT | MOD_NOREPEAT, VK_SPACE)` takes over the
//! standard Windows system window menu (`Alt+Space`) without reporting a conflict. Windows
//! only returns `ERROR_HOTKEY_ALREADY_REGISTERED` when another application has already
//! registered `Alt+Space` as a global hotkey; in that case Vane falls back cleanly to
//! `Ctrl+Alt+Space` and surfaces the conflict status in the launcher UI.

use std::ffi::c_void;
use std::mem::size_of_val;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vane_ui::summon::{
    BASE_DPI, FALLBACK_HOTKEY_LABEL, FocusOutcome, HostCommand, HostCommander, HotkeyChoice,
    HotkeyRegistration, MonitorWorkArea, NativeWindowHandle, PREFERRED_HOTKEY_LABEL, RectPx,
    WindowHost,
};
use vane_ui::theme::SystemAccessibility;
use windows_sys::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, HWND, POINT};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmIsCompositionEnabled, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow,
};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetMessageW, HWND_TOPMOST, IsWindowVisible, MSG,
    PostThreadMessageW, SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SW_HIDE, SW_SHOW,
    SWP_NOACTIVATE, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_APP, WM_HOTKEY, WM_QUIT,
};
use windows_sys::core::BOOL;

use super::focus;
use crate::settings::rebind::{
    HotkeyBinding, HotkeyHandle, HotkeyModifiers, HotkeyRegError, HotkeyRegistrar,
};

const HOTKEY_ID: i32 = 1;
const WM_HOTKEY_OP: u32 = WM_APP + 2;
const HOTKEY_OP_TIMEOUT: Duration = Duration::from_secs(2);

/// Win32 [`WindowHost`] driving Vane's pre-created hidden frameless popup window.
#[derive(Debug, Default)]
pub struct WindowsHost;

impl WindowsHost {
    /// Create a new Windows platform host.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }
}

impl WindowHost for WindowsHost {
    fn system_accessibility(&self) -> SystemAccessibility {
        SystemAccessibility {
            high_contrast: high_contrast_enabled(),
            reduced_transparency: transparency_disabled(),
            reduced_motion: animations_disabled(),
            backdrop_supported: dwm_composition_enabled(),
        }
    }

    fn configure_window(&self, handle: NativeWindowHandle) {
        round_corners(handle.0 as HWND);
    }

    fn invoking_monitor(&self) -> Option<MonitorWorkArea> {
        query_invoking_monitor()
    }

    fn show_and_focus(&self, handle: NativeWindowHandle, target: Option<RectPx>) -> FocusOutcome {
        let hwnd = handle.0 as HWND;
        if let Some(rect) = target {
            // SAFETY: `hwnd` is Vane's own pre-created window handle; positioning with
            // `SWP_NOACTIVATE` prepares exact physical bounds before revealing and focusing.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOACTIVATE,
                );
            }
        }
        // SAFETY: `hwnd` is Vane's own window handle; `ShowWindow` safely ignores a closed HWND.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        match focus::activate_window(handle.0) {
            Ok(()) => FocusOutcome::Focused,
            Err(error) => {
                tracing::warn!(%error, "foreground activation denied on summon");
                FocusOutcome::Denied
            }
        }
    }

    fn hide(&self, handle: NativeWindowHandle) {
        // SAFETY: `handle` is Vane's own window handle; `ShowWindow` safely ignores a closed HWND.
        unsafe {
            let _ = ShowWindow(handle.0 as HWND, SW_HIDE);
        }
    }

    fn is_visible_and_focused(&self, handle: NativeWindowHandle) -> bool {
        let hwnd = handle.0 as HWND;
        // SAFETY: Both calls read OS window state without mutating memory.
        unsafe { IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd }
    }

    fn starts_hidden(&self) -> bool {
        true
    }
}

enum HotkeyOp {
    Register {
        binding: HotkeyBinding,
        reply: mpsc::SyncSender<Result<HotkeyHandle, HotkeyRegError>>,
    },
    Unregister {
        handle: HotkeyHandle,
        reply: mpsc::SyncSender<Result<(), HotkeyRegError>>,
    },
}

/// Thread-safe proxy forwarding [`HotkeyRegistrar`] calls onto the Win32 hotkey pump thread.
pub struct HotkeyThreadRegistrar {
    thread_id: Arc<AtomicU32>,
    op_tx: mpsc::SyncSender<HotkeyOp>,
}

impl HotkeyThreadRegistrar {
    fn wake_hotkey_thread(&self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Posting `WM_HOTKEY_OP` wakes `GetMessageW` on our own hotkey pump thread.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_HOTKEY_OP, 0, 0);
            }
        }
    }
}

impl HotkeyRegistrar for HotkeyThreadRegistrar {
    fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.op_tx
            .try_send(HotkeyOp::Register {
                binding,
                reply: reply_tx,
            })
            .map_err(|_| HotkeyRegError::OsError(0))?;
        self.wake_hotkey_thread();
        reply_rx
            .recv_timeout(HOTKEY_OP_TIMEOUT)
            .map_err(|_| HotkeyRegError::OsError(0))?
    }

    fn unregister(&mut self, handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.op_tx
            .try_send(HotkeyOp::Unregister {
                handle,
                reply: reply_tx,
            })
            .map_err(|_| HotkeyRegError::OsError(0))?;
        self.wake_hotkey_thread();
        reply_rx
            .recv_timeout(HOTKEY_OP_TIMEOUT)
            .map_err(|_| HotkeyRegError::OsError(0))?
    }
}

/// Initial active shortcut registered when [`HotkeyListener`] starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialHotkey {
    /// Active global shortcut registered with Win32.
    pub binding: HotkeyBinding,
    /// Slot handle bound on the hotkey message-pump thread.
    pub handle: HotkeyHandle,
}

/// Owned background thread listening for Vane's global Windows summon hotkey (`WM_HOTKEY`).
pub struct HotkeyListener {
    thread_id: Arc<AtomicU32>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    /// Spawn the Win32 hotkey thread with `initial`, returning a live transactional registrar.
    pub fn spawn_with_binding(
        commander: HostCommander,
        initial: HotkeyBinding,
    ) -> std::io::Result<(Self, HotkeyThreadRegistrar, Option<InitialHotkey>)> {
        let thread_id = Arc::new(AtomicU32::new(0));
        let shared_tid = Arc::clone(&thread_id);
        let (op_tx, op_rx) = mpsc::sync_channel::<HotkeyOp>(8);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<InitialHotkey>>(1);
        let join = thread::Builder::new()
            .name("vane-hotkey".to_owned())
            .spawn(move || run_hotkey_loop(commander, initial, shared_tid, op_rx, ready_tx))?;
        let active = ready_rx.recv_timeout(HOTKEY_OP_TIMEOUT).ok().flatten();
        let registrar = HotkeyThreadRegistrar {
            thread_id: Arc::clone(&thread_id),
            op_tx,
        };
        Ok((
            Self {
                thread_id,
                join: Some(join),
            },
            registrar,
            active,
        ))
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Posting `WM_QUIT` to our own hotkey thread wakes `GetMessageW` cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_hotkey_loop(
    commander: HostCommander,
    initial: HotkeyBinding,
    shared_tid: Arc<AtomicU32>,
    op_rx: mpsc::Receiver<HotkeyOp>,
    ready_tx: mpsc::SyncSender<Option<InitialHotkey>>,
) {
    // SAFETY: `GetCurrentThreadId` returns the current Win32 thread identifier.
    let tid = unsafe { GetCurrentThreadId() };
    shared_tid.store(tid, Ordering::Release);

    let mut registrar = Win32HotkeyRegistrar::new();
    let mut live_handles: Vec<HotkeyHandle> = Vec::new();
    let (registration, active) = register_startup_hotkey(&mut registrar, initial);
    if let Some(slot) = active {
        live_handles.push(slot.handle);
    }
    let _ = commander.try_send(HostCommand::HotkeyStatus(registration));
    let _ = ready_tx.send(active);

    // SAFETY: `MSG` is plain old data; all zeroes is a valid initial value.
    let mut message: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: Valid mutable `MSG` pointer; a null HWND reads this thread's own message queue.
    while unsafe { GetMessageW(&raw mut message, ptr::null_mut(), 0, 0) } > 0 {
        if message.message == WM_HOTKEY {
            let received_at = Instant::now();
            let _ = commander.try_send(HostCommand::ToggleSummon { received_at });
        } else if message.message == WM_HOTKEY_OP {
            drain_hotkey_ops(&op_rx, &mut registrar, &mut live_handles);
        }
    }

    for handle in live_handles {
        let _ = registrar.unregister(handle);
    }
}

fn register_startup_hotkey(
    registrar: &mut Win32HotkeyRegistrar,
    initial: HotkeyBinding,
) -> (HotkeyRegistration, Option<InitialHotkey>) {
    // Note: `RegisterHotKey(MOD_ALT, VK_SPACE)` intentionally takes over the Windows system
    // window menu without reporting a conflict; `ERROR_HOTKEY_ALREADY_REGISTERED` is only
    // returned when another app already registered `Alt+Space`, in which case we fall back to
    // `Ctrl+Alt+Space`.
    match registrar.register(initial) {
        Ok(handle) => (
            HotkeyRegistration::Registered(HotkeyChoice::Primary),
            Some(InitialHotkey {
                binding: initial,
                handle,
            }),
        ),
        Err(HotkeyRegError::AlreadyRegistered) if initial == HotkeyBinding::primary_default() => {
            let fallback = HotkeyBinding::fallback_default();
            match registrar.register(fallback) {
                Ok(handle) => (
                    HotkeyRegistration::ConflictFallback {
                        preferred: PREFERRED_HOTKEY_LABEL,
                        active: FALLBACK_HOTKEY_LABEL,
                    },
                    Some(InitialHotkey {
                        binding: fallback,
                        handle,
                    }),
                ),
                Err(_) => (HotkeyRegistration::Unavailable, None),
            }
        }
        Err(_) => {
            let fallback = HotkeyBinding::fallback_default();
            if initial != fallback
                && let Ok(handle) = registrar.register(fallback)
            {
                return (
                    HotkeyRegistration::Registered(HotkeyChoice::Fallback),
                    Some(InitialHotkey {
                        binding: fallback,
                        handle,
                    }),
                );
            }
            (HotkeyRegistration::Unavailable, None)
        }
    }
}

fn drain_hotkey_ops(
    op_rx: &mpsc::Receiver<HotkeyOp>,
    registrar: &mut Win32HotkeyRegistrar,
    live_handles: &mut Vec<HotkeyHandle>,
) {
    while let Ok(op) = op_rx.try_recv() {
        match op {
            HotkeyOp::Register { binding, reply } => {
                let res = registrar.register(binding);
                if let Ok(handle) = res {
                    live_handles.push(handle);
                }
                let _ = reply.send(res);
            }
            HotkeyOp::Unregister { handle, reply } => {
                let res = registrar.unregister(handle);
                live_handles.retain(|h| *h != handle);
                let _ = reply.send(res);
            }
        }
    }
}

fn query_invoking_monitor() -> Option<MonitorWorkArea> {
    let hmonitor = monitor_from_cursor_or_foreground()?;
    let mut info: MONITORINFO = MONITORINFO {
        cbSize: size_of_val(&MONITORINFO::default()) as u32,
        ..MONITORINFO::default()
    };
    // SAFETY: `info.cbSize` is initialized to `size_of::<MONITORINFO>()` before calling Win32.
    let ok = unsafe { GetMonitorInfoW(hmonitor, &raw mut info) };
    if ok == 0 {
        return None;
    }
    let work = info.rcWork;
    let width = work.right.saturating_sub(work.left);
    let height = work.bottom.saturating_sub(work.top);
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(MonitorWorkArea {
        work_area: RectPx {
            x: work.left,
            y: work.top,
            width,
            height,
        },
        dpi: monitor_effective_dpi(hmonitor),
    })
}

fn monitor_from_cursor_or_foreground() -> Option<HMONITOR> {
    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: Valid mutable `POINT` pointer.
    let has_cursor = unsafe { GetCursorPos(&raw mut pt) } != 0;
    let monitor = if has_cursor {
        // SAFETY: Pure display query returning nearest monitor handle.
        unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }
    } else {
        // SAFETY: Pure display query falling back to foreground window or primary monitor.
        unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY) }
    };
    if monitor.is_null() {
        None
    } else {
        Some(monitor)
    }
}

fn monitor_effective_dpi(hmonitor: HMONITOR) -> u32 {
    let mut dpi_x: u32 = BASE_DPI;
    let mut dpi_y: u32 = BASE_DPI;
    // SAFETY: Valid out-pointers for `dpi_x` and `dpi_y`; `hmonitor` is non-null.
    let hr =
        unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) };
    if hr >= 0 && dpi_x > 0 {
        dpi_x
    } else {
        BASE_DPI
    }
}

fn round_corners(hwnd: HWND) {
    let preference = DWMWCP_ROUND;
    // SAFETY: `hwnd` is Vane's live window and pointer matches `size_of_val(&preference)`.
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const preference).cast::<c_void>(),
            size_of_val(&preference) as u32,
        )
    };
    if hr < 0 {
        tracing::debug!(hr, "DWM rounded window corners unavailable");
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Probe Windows High Contrast mode (`SPI_GETHIGHCONTRAST` / `HCF_HIGHCONTRASTON`).
pub fn high_contrast_enabled() -> bool {
    let mut hc = HIGHCONTRASTW {
        cbSize: size_of_val(&HIGHCONTRASTW::default()) as u32,
        ..HIGHCONTRASTW::default()
    };
    // SAFETY: `hc.cbSize` is initialized to `size_of::<HIGHCONTRASTW>()` and passed as valid out buffer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            (&raw mut hc).cast::<c_void>(),
            0,
        )
    };
    ok != 0 && (hc.dwFlags & HCF_HIGHCONTRASTON) != 0
}

/// Probe Windows Personalization > Transparency effects (`EnableTransparency == 0`).
pub fn transparency_disabled() -> bool {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("EnableTransparency");
    let mut data: u32 = 1;
    let mut size = size_of_val(&data) as u32;
    // SAFETY: NUL-terminated UTF-16 names and a buffer sized for one `DWORD`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&raw mut data).cast::<c_void>(),
            &raw mut size,
        )
    };
    status == 0 && data == 0
}

/// Probe Windows Accessibility > Visual effects > Animation effects (`SPI_GETCLIENTAREAANIMATION`).
pub fn animations_disabled() -> bool {
    let mut enabled: BOOL = 1;
    // SAFETY: `SPI_GETCLIENTAREAANIMATION` writes one `BOOL` to the provided out pointer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&raw mut enabled).cast::<c_void>(),
            0,
        )
    };
    ok != 0 && enabled == 0
}

/// Probe whether DWM desktop composition is active (required for Acrylic/Mica backdrops).
pub fn dwm_composition_enabled() -> bool {
    let mut enabled: BOOL = 0;
    // SAFETY: Valid mutable `BOOL` out-pointer.
    let hr = unsafe { DwmIsCompositionEnabled(&raw mut enabled) };
    hr >= 0 && enabled != 0
}

/// Win32 [`HotkeyRegistrar`] binding global shortcuts to the calling thread's message queue.
///
/// Assigns monotonically increasing IDs inside Win32's application hotkey range (`1..=0xBFFF`)
/// so transactional rebinding registers the replacement slot before retiring the previous one.
#[derive(Debug)]
pub struct Win32HotkeyRegistrar {
    next_id: i32,
}

impl Default for Win32HotkeyRegistrar {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32HotkeyRegistrar {
    /// Create a thread-local Win32 global hotkey registrar.
    #[must_use]
    pub const fn new() -> Self {
        Self { next_id: HOTKEY_ID }
    }

    fn alloc_slot_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id = if id >= 0xBFFF { HOTKEY_ID } else { id + 1 };
        id
    }
}

impl HotkeyRegistrar for Win32HotkeyRegistrar {
    fn register(&mut self, binding: HotkeyBinding) -> Result<HotkeyHandle, HotkeyRegError> {
        binding.validate()?;
        let id = self.alloc_slot_id();
        let mods = win32_modifiers(binding.modifiers) | MOD_NOREPEAT;
        let vk = binding.key.virtual_key();
        // SAFETY: Passing a null HWND binds the hotkey slot to the calling thread's message queue.
        let ok = unsafe { RegisterHotKey(ptr::null_mut(), id, mods, vk) };
        if ok != 0 {
            return Ok(HotkeyHandle(id));
        }
        // SAFETY: Reads thread-local Win32 error immediately after failed `RegisterHotKey`.
        let err = unsafe { GetLastError() };
        if err == ERROR_HOTKEY_ALREADY_REGISTERED {
            Err(HotkeyRegError::AlreadyRegistered)
        } else {
            Err(HotkeyRegError::OsError(err))
        }
    }

    fn unregister(&mut self, handle: HotkeyHandle) -> Result<(), HotkeyRegError> {
        // SAFETY: Unregisters a hotkey slot bound to this thread's null-HWND message queue.
        let ok = unsafe { UnregisterHotKey(ptr::null_mut(), handle.0) };
        if ok != 0 {
            return Ok(());
        }
        // SAFETY: Reads thread-local Win32 error immediately after failed `UnregisterHotKey`.
        Err(HotkeyRegError::OsError(unsafe { GetLastError() }))
    }
}

fn win32_modifiers(mods: HotkeyModifiers) -> HOT_KEY_MODIFIERS {
    let mut flags: HOT_KEY_MODIFIERS = 0;
    if mods.ctrl {
        flags |= MOD_CONTROL;
    }
    if mods.alt {
        flags |= MOD_ALT;
    }
    if mods.shift {
        flags |= MOD_SHIFT;
    }
    if mods.win {
        flags |= MOD_WIN;
    }
    flags
}
