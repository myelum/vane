//! System tray icon lifecycle and menu command dispatch for Vane.
//!
//! Provides a platform-independent [`TrayController`] state machine covering add,
//! Explorer-restart (`TaskbarCreated`) re-add, menu dispatch (`Open`, `Settings`, `Quit`),
//! and idempotent removal on drop, paired with a Win32 `Shell_NotifyIconW` host on Windows.

use std::cell::RefCell;
use std::time::Instant;

use vane_ui::summon::HostCommand;

/// Default tooltip shown on Vane's notification-area icon.
pub const DEFAULT_TRAY_TOOLTIP: &str = "Vane";

/// Commands exposed in Vane's system tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Summon and focus the resident launcher panel.
    Open,
    /// Open Vane's Settings Workbench.
    Settings,
    /// Exit the resident Vane process cleanly.
    Quit,
}

impl TrayCommand {
    /// Stable Win32 popup-menu item identifier for this command.
    #[must_use]
    pub const fn menu_id(self) -> u16 {
        match self {
            Self::Open => 1001,
            Self::Settings => 1002,
            Self::Quit => 1003,
        }
    }

    /// Map a Win32 popup-menu item identifier back into a [`TrayCommand`].
    #[must_use]
    pub const fn from_menu_id(id: u16) -> Option<Self> {
        match id {
            1001 => Some(Self::Open),
            1002 => Some(Self::Settings),
            1003 => Some(Self::Quit),
            _ => None,
        }
    }

    /// Convert tray commands handled directly by the resident summon controller into a [`HostCommand`].
    ///
    /// Returns `None` for [`TrayCommand::Settings`], which routes to the Workbench opener.
    #[must_use]
    pub const fn to_host_command(self, received_at: Instant) -> Option<HostCommand> {
        match self {
            Self::Open => Some(HostCommand::Summon { received_at }),
            Self::Settings => None,
            Self::Quit => Some(HostCommand::Quit),
        }
    }
}

/// Errors returned while creating, re-adding, or removing the system tray icon.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrayError {
    /// Platform refused to add the notification-area icon.
    #[error("could not add tray icon: {0}")]
    AddFailed(String),
    /// Platform refused to remove the notification-area icon.
    #[error("could not remove tray icon: {0}")]
    RemoveFailed(String),
    /// Hidden Win32 tray host window or thread failed to initialize.
    #[error("could not initialize tray host window: {0}")]
    WindowInitFailed(String),
}

/// Platform backend implementing low-level tray icon add and remove operations.
pub trait TrayBackend {
    /// Register or re-register the notification-area icon with `tooltip`.
    fn add_icon(&mut self, tooltip: &str) -> Result<(), TrayError>;

    /// Remove the notification-area icon cleanly.
    fn remove_icon(&mut self) -> Result<(), TrayError>;
}

/// Platform-independent tray icon state machine resilient to Explorer restarts.
pub struct TrayController<B: TrayBackend> {
    backend: B,
    tooltip: String,
    icon_present: bool,
    add_count: u32,
    readd_count: u32,
    last_command: Option<TrayCommand>,
    on_command: Box<dyn FnMut(TrayCommand) + Send>,
}

impl<B: TrayBackend> TrayController<B> {
    /// Create the tray controller and immediately add the initial tray icon.
    pub fn new<F>(
        mut backend: B,
        tooltip: impl Into<String>,
        on_command: F,
    ) -> Result<Self, TrayError>
    where
        F: FnMut(TrayCommand) + Send + 'static,
    {
        let tooltip = tooltip.into();
        backend.add_icon(&tooltip)?;
        Ok(Self {
            backend,
            tooltip,
            icon_present: true,
            add_count: 1,
            readd_count: 0,
            last_command: None,
            on_command: Box::new(on_command),
        })
    }

    /// Re-add the tray icon after Explorer restarts and broadcasts `TaskbarCreated`.
    pub fn handle_taskbar_created(&mut self) -> Result<(), TrayError> {
        self.backend.add_icon(&self.tooltip)?;
        self.icon_present = true;
        self.add_count = self.add_count.saturating_add(1);
        self.readd_count = self.readd_count.saturating_add(1);
        Ok(())
    }

    /// Dispatch a selected tray menu command to the registered callback.
    pub fn dispatch_command(&mut self, command: TrayCommand) {
        self.last_command = Some(command);
        (self.on_command)(command);
    }

    /// Idempotently remove the tray icon if currently registered.
    pub fn remove(&mut self) -> Result<(), TrayError> {
        if !self.icon_present {
            return Ok(());
        }
        self.icon_present = false;
        self.backend.remove_icon()
    }

    /// `true` while the tray icon is currently registered with the shell.
    #[must_use]
    pub const fn is_icon_present(&self) -> bool {
        self.icon_present
    }

    /// Total number of successful icon registrations (initial add + `TaskbarCreated` re-adds).
    #[must_use]
    pub const fn add_count(&self) -> u32 {
        self.add_count
    }

    /// Number of `TaskbarCreated` recovery re-adds performed so far.
    #[must_use]
    pub const fn readd_count(&self) -> u32 {
        self.readd_count
    }

    /// Most recently dispatched tray menu command, if any.
    #[must_use]
    pub const fn last_command(&self) -> Option<TrayCommand> {
        self.last_command
    }

    /// Borrow the underlying backend (primarily for diagnostics and tests).
    #[must_use]
    pub const fn backend(&self) -> &B {
        &self.backend
    }
}

impl<B: TrayBackend> Drop for TrayController<B> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Executes a modal context-menu callback without holding any mutable borrow of `slot`
/// across the modal loop, then re-checks liveness before dispatching the selected command.
///
/// Used to enforce the Win32 `TrackPopupMenu` re-entrancy contract: nested window messages
/// (`WM_SETTINGCHANGE`, `TaskbarCreated`, `WM_NCDESTROY`) may re-enter `tray_wnd_proc`
/// while the popup menu is open and safely borrow or drop `slot`.
pub fn run_modal_menu_without_borrow<B, F>(
    slot: &RefCell<Option<TrayController<B>>>,
    show_menu: F,
) -> Option<TrayCommand>
where
    B: TrayBackend,
    F: FnOnce() -> Option<TrayCommand>,
{
    let chosen = show_menu()?;
    if let Ok(mut guard) = slot.try_borrow_mut()
        && let Some(controller) = guard.as_mut()
    {
        controller.dispatch_command(chosen);
        return Some(chosen);
    }
    None
}

#[cfg(windows)]
pub use windows_impl::WindowsTray;

#[cfg(windows)]
mod windows_impl {
    use std::cell::RefCell;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
        GetWindowLongPtrW, IDI_APPLICATION, LoadIconW, MF_STRING, MSG, PostMessageW,
        PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON,
        SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_DWMCOMPOSITIONCHANGED, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCDESTROY, WM_NULL,
        WM_RBUTTONUP, WM_SETTINGCHANGE, WM_THEMECHANGED, WNDCLASSEXW, WS_EX_TOOLWINDOW,
        WS_OVERLAPPED,
    };

    use super::{DEFAULT_TRAY_TOOLTIP, TrayBackend, TrayCommand, TrayController, TrayError};
    use crate::resident::app_icon;

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    const TRAY_ICON_ID: u32 = 1;
    const WINDOW_CLASS: &str = "VaneResidentTrayWindow";

    /// Owned Windows notification-area tray icon hosted on a dedicated message-pump thread.
    ///
    /// Uses a hidden top-level window (never `HWND_MESSAGE`) so `TaskbarCreated` broadcasts
    /// from Explorer restarts are delivered and re-add the tray icon automatically.
    pub struct WindowsTray {
        hwnd: usize,
        join: Option<JoinHandle<()>>,
    }

    impl WindowsTray {
        /// Spawn the Windows tray thread and add Vane's tray icon (`Open`, `Settings`, `Quit`).
        pub fn spawn<F>(on_command: F) -> Result<Self, TrayError>
        where
            F: FnMut(TrayCommand) + Send + 'static,
        {
            Self::spawn_with_system_events(on_command, || {})
        }

        /// Spawn the Windows tray thread and also notify `on_system_change` on live OS
        /// accessibility, theme, or DWM composition broadcasts (`WM_SETTINGCHANGE`, etc.).
        pub fn spawn_with_system_events<F, S>(
            on_command: F,
            on_system_change: S,
        ) -> Result<Self, TrayError>
        where
            F: FnMut(TrayCommand) + Send + 'static,
            S: FnMut() + Send + 'static,
        {
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, TrayError>>(1);
            let join = thread::Builder::new()
                .name("vane-tray".to_owned())
                .spawn(move || {
                    run_tray_thread(Box::new(on_command), Box::new(on_system_change), ready_tx);
                })
                .map_err(|err| TrayError::WindowInitFailed(err.to_string()))?;

            match ready_rx.recv() {
                Ok(Ok(hwnd)) => Ok(Self {
                    hwnd,
                    join: Some(join),
                }),
                Ok(Err(error)) => {
                    let _ = join.join();
                    Err(error)
                }
                Err(_) => {
                    let _ = join.join();
                    Err(TrayError::WindowInitFailed(
                        "tray thread exited before ready".to_owned(),
                    ))
                }
            }
        }
    }

    impl Drop for WindowsTray {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                // SAFETY: `self.hwnd` is our own hidden tray window; `WM_CLOSE` ends its pump.
                unsafe {
                    let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
                }
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    struct Win32TrayBackend {
        hwnd: HWND,
    }

    impl TrayBackend for Win32TrayBackend {
        fn add_icon(&mut self, tooltip: &str) -> Result<(), TrayError> {
            let nid = build_notify_icon_data(self.hwnd, tooltip);
            // SAFETY: `nid.cbSize` is initialized and `self.hwnd` is our live hidden window.
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) };
            if ok == 0 {
                return Err(TrayError::AddFailed(
                    "Shell_NotifyIconW(NIM_ADD) failed".to_owned(),
                ));
            }
            Ok(())
        }

        fn remove_icon(&mut self) -> Result<(), TrayError> {
            let nid = build_notify_icon_data(self.hwnd, "");
            // SAFETY: Removes the tray icon associated with `self.hwnd` and `TRAY_ICON_ID`.
            let ok = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const nid) };
            if ok == 0 {
                return Err(TrayError::RemoveFailed(
                    "Shell_NotifyIconW(NIM_DELETE) failed".to_owned(),
                ));
            }
            Ok(())
        }
    }

    struct TrayWindowState {
        taskbar_created_msg: u32,
        controller: Option<TrayController<Win32TrayBackend>>,
        on_system_change: Box<dyn FnMut() + Send>,
    }

    fn run_tray_thread(
        on_command: Box<dyn FnMut(TrayCommand) + Send>,
        on_system_change: Box<dyn FnMut() + Send>,
        ready_tx: mpsc::SyncSender<Result<usize, TrayError>>,
    ) {
        let taskbar_msg_name = wide("TaskbarCreated");
        // SAFETY: `taskbar_msg_name` is NUL-terminated UTF-16.
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

        let hwnd = match create_tray_window() {
            Ok(hwnd) => hwnd,
            Err(error) => {
                let _ = ready_tx.send(Err(error));
                return;
            }
        };

        let controller = match TrayController::new(
            Win32TrayBackend { hwnd },
            DEFAULT_TRAY_TOOLTIP,
            on_command,
        ) {
            Ok(ctrl) => ctrl,
            Err(error) => {
                // SAFETY: `GWLP_USERDATA` has not been set yet; destroying `hwnd` frees it cleanly.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                let _ = ready_tx.send(Err(error));
                return;
            }
        };

        let state = Box::new(RefCell::new(TrayWindowState {
            taskbar_created_msg,
            controller: Some(controller),
            on_system_change,
        }));
        let state_ptr = Box::into_raw(state);
        // SAFETY: `hwnd` is owned by this thread; `WM_NCDESTROY` frees `state_ptr` exactly once.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        }
        let _ = ready_tx.send(Ok(hwnd as usize));

        // SAFETY: `MSG` is plain old data; all zeroes is a valid initial state.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: `msg` is valid mutable storage; null HWND reads this thread's own queue.
        while unsafe { GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) } > 0 {
            // SAFETY: Dispatches each dequeued message to `tray_wnd_proc` on this thread.
            unsafe {
                let _ = TranslateMessage(&raw const msg);
                let _ = DispatchMessageW(&raw const msg);
            }
        }
    }

    fn create_tray_window() -> Result<HWND, TrayError> {
        let class_name = wide(WINDOW_CLASS);
        // SAFETY: Passing NULL returns the current module handle without transferring ownership.
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..WNDCLASSEXW::default()
        };
        // SAFETY: Registers (or reuses) our thread's hidden tray window class.
        unsafe {
            let _ = RegisterClassExW(&raw const wc);
        }
        // SAFETY: Top-level hidden window (null parent) receives `TaskbarCreated` broadcasts.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(TrayError::WindowInitFailed(
                "CreateWindowExW returned null".to_owned(),
            ));
        }
        Ok(hwnd)
    }

    fn read_state_ptr(hwnd: HWND) -> *mut RefCell<TrayWindowState> {
        // SAFETY: Reads back the `RefCell<TrayWindowState>` pointer stored in `GWLP_USERDATA`.
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<TrayWindowState> }
    }

    fn with_state_mut(hwnd: HWND, f: impl FnOnce(&mut TrayWindowState)) {
        let ptr = read_state_ptr(hwnd);
        if ptr.is_null() {
            return;
        }
        // SAFETY: `ptr` is valid on this owning tray thread until `WM_NCDESTROY` clears
        // `GWLP_USERDATA` and frees the `Box`; `RefCell::try_borrow_mut` forbids aliasing UB.
        if let Ok(mut guard) = unsafe { &*ptr }.try_borrow_mut() {
            f(&mut guard);
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLOSE {
            // SAFETY: No borrow of `TrayWindowState` is held while `DestroyWindow` delivers
            // synchronous `WM_DESTROY` and `WM_NCDESTROY` messages.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return 0;
        }
        if msg == WM_NCDESTROY {
            let state_ptr = read_state_ptr(hwnd);
            if !state_ptr.is_null() {
                // SAFETY: Clears user data first and frees `TrayWindowState` exactly once.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr));
                }
            }
            return 0;
        }
        if handle_tray_message(hwnd, msg, lparam) {
            return 0;
        }
        // SAFETY: Delegates unhandled messages to default Win32 window procedure with no borrows held.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn remove_tray_icon(state: &mut TrayWindowState) {
        if let Some(controller) = state.controller.as_mut() {
            let _ = controller.remove();
        }
    }

    fn dispatch_tray_command(state: &mut TrayWindowState, cmd: TrayCommand) {
        if let Some(controller) = state.controller.as_mut() {
            controller.dispatch_command(cmd);
        }
    }

    fn try_handle_taskbar_created(state: &mut TrayWindowState, msg: u32) -> bool {
        if state.taskbar_created_msg == 0 || msg != state.taskbar_created_msg {
            return false;
        }
        if let Some(controller) = state.controller.as_mut()
            && let Err(error) = controller.handle_taskbar_created()
        {
            tracing::warn!(%error, "could not re-add tray icon after TaskbarCreated");
        }
        true
    }

    fn handle_tray_message(hwnd: HWND, msg: u32, lparam: LPARAM) -> bool {
        if msg == WM_DESTROY {
            with_state_mut(hwnd, remove_tray_icon);
            // SAFETY: Exits the dedicated tray thread's `GetMessageW` loop cleanly.
            unsafe { PostQuitMessage(0) };
            return true;
        }
        if msg == WM_TRAY_ICON {
            handle_tray_icon_event(hwnd, lparam);
            return true;
        }
        if matches!(
            msg,
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOMPOSITIONCHANGED
        ) {
            with_state_mut(hwnd, |state| (state.on_system_change)());
            return false;
        }
        let mut handled_taskbar = false;
        with_state_mut(hwnd, |state| {
            handled_taskbar = try_handle_taskbar_created(state, msg);
        });
        handled_taskbar
    }

    fn handle_tray_icon_event(hwnd: HWND, lparam: LPARAM) {
        let event = (lparam as u32) & 0xFFFF;
        match event {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                with_state_mut(hwnd, |state| {
                    dispatch_tray_command(state, TrayCommand::Open)
                });
            }
            WM_RBUTTONUP | WM_CONTEXTMENU => {
                // Hold ZERO references into `GWLP_USERDATA` across modal `TrackPopupMenu`,
                // then re-read `GWLP_USERDATA` afterward in case `WM_NCDESTROY` arrived mid-menu.
                if let Some(cmd) = show_context_menu(hwnd) {
                    with_state_mut(hwnd, |state| dispatch_tray_command(state, cmd));
                }
            }
            _ => {}
        }
    }

    fn show_context_menu(hwnd: HWND) -> Option<TrayCommand> {
        // SAFETY: Creates a temporary Win32 popup menu destroyed before returning.
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return None;
        }
        let items = [
            (TrayCommand::Open, "Open"),
            (TrayCommand::Settings, "Settings"),
            (TrayCommand::Quit, "Quit"),
        ];
        for (cmd, label) in items {
            let text = wide(label);
            // SAFETY: `menu` is valid and `text` is NUL-terminated UTF-16.
            unsafe {
                let _ = AppendMenuW(menu, MF_STRING, usize::from(cmd.menu_id()), text.as_ptr());
            }
        }
        let mut cursor = POINT { x: 0, y: 0 };
        // SAFETY: Queries current cursor coordinates, focuses `hwnd` per Win32 tray rules,
        // displays the modal menu synchronously, posts `WM_NULL`, and destroys the menu.
        let chosen = unsafe {
            let _ = GetCursorPos(&raw mut cursor);
            let _ = SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                cursor.x,
                cursor.y,
                0,
                hwnd,
                ptr::null(),
            );
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            let _ = DestroyMenu(menu);
            selected
        };
        u16::try_from(chosen)
            .ok()
            .and_then(TrayCommand::from_menu_id)
    }

    fn build_notify_icon_data(hwnd: HWND, tooltip: &str) -> NOTIFYICONDATAW {
        let mut tip = [0u16; 128];
        for (slot, unit) in tip.iter_mut().take(127).zip(tooltip.encode_utf16()) {
            *slot = unit;
        }
        // SAFETY: Pure metric query with a valid index.
        let edge = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let hicon = app_icon::load_app_icon(edge).unwrap_or_else(|| {
            // SAFETY: Loads the standard application icon handle without allocating owned
            // resources; only reached when the Vane icon resource is not embedded.
            unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
        });
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: hicon,
            szTip: tip,
            ..NOTIFYICONDATAW::default()
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
