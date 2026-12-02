//! Typed application launch dispatch with strict boundary validation.
//!
//! Launches Win32 shortcuts and executables via `ShellExecuteW` (`"open"` verb) or explicit
//! argv spawning, and activates packaged UWP/MSIX apps via `IApplicationActivationManager`
//! after strict AUMID allowlist validation. Never builds shell command strings or runs `cmd.exe`.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;
use vane_core::rank::Launch;

/// Maximum accepted byte length for a Windows Application User Model ID (AUMID).
pub const MAX_AUMID_LEN: usize = 256;

/// Typed error returned when an application launch target is invalid, missing, or refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LaunchError {
    /// Shortcut or executable target path does not exist on disk or is not a file.
    #[error("launch target does not exist: {}", .0.display())]
    MissingTarget(PathBuf),
    /// Target path is empty or contains embedded NUL characters.
    #[error("launch target path is invalid: {}", .0.display())]
    InvalidTargetPath(PathBuf),
    /// Packaged AppUserModelId failed strict allowlist validation.
    #[error("invalid application user model id: {0}")]
    InvalidAumid(String),
    /// Direct program argument list contained an invalid NUL character.
    #[error("program argument list contains an invalid NUL byte")]
    InvalidProgramArgs,
    /// Operating system failed to launch or activate the validated target.
    #[error("failed to launch {target}: {detail}")]
    ActivationFailed {
        /// Target path or AUMID that failed to launch.
        target: String,
        /// OS error code or diagnostic message.
        detail: String,
    },
    /// Native Windows launch dispatch is unavailable on this host platform.
    #[error("native Windows application launch is unsupported on this platform")]
    UnsupportedPlatform,
}

/// Platform capability boundary for executing validated typed [`Launch`] targets.
pub trait LaunchBackend: Send + Sync + 'static {
    /// Open an existing `.lnk` shortcut via native shell `"open"` verb.
    fn open_shortcut(&self, path: &Path) -> Result<(), LaunchError>;

    /// Launch an existing executable with an explicit argument array (never a shell string).
    fn open_program(&self, program: &Path, args: &[String]) -> Result<(), LaunchError>;

    /// Activate a validated packaged application by its `AppUserModelId`.
    fn activate_aumid(&self, aumid: &str) -> Result<(), LaunchError>;
}

/// Validate a Windows `AppUserModelId` against a strict safe character allowlist.
///
/// Permits ASCII alphanumerics plus `.`, `-`, `_`, `!`, `{`, and `}`, rejects empty values,
/// values over [`MAX_AUMID_LEN`] bytes, path traversal (`..`), slashes, whitespace, quotes,
/// control characters, shell metacharacters, and malformed `!` separators.
pub fn validate_aumid(raw: &str) -> Result<&str, LaunchError> {
    if raw.is_empty() || raw.len() > MAX_AUMID_LEN {
        return Err(LaunchError::InvalidAumid(raw.to_owned()));
    }
    if raw.contains("..") {
        return Err(LaunchError::InvalidAumid(raw.to_owned()));
    }
    let mut has_alnum = false;
    let mut bang_count = 0usize;
    for byte in raw.bytes() {
        let allowed =
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'!' | b'{' | b'}');
        if !allowed {
            return Err(LaunchError::InvalidAumid(raw.to_owned()));
        }
        if byte.is_ascii_alphanumeric() {
            has_alnum = true;
        }
        if byte == b'!' {
            bang_count += 1;
        }
    }
    if !has_alnum || bang_count > 1 {
        return Err(LaunchError::InvalidAumid(raw.to_owned()));
    }
    if let Some((family, app_id)) = raw.split_once('!')
        && (family.is_empty() || app_id.is_empty())
    {
        return Err(LaunchError::InvalidAumid(raw.to_owned()));
    }
    Ok(raw)
}

/// Validate that a shortcut or executable target path is well-formed and exists as a file.
pub fn validate_file_target(path: &Path) -> Result<(), LaunchError> {
    let raw = path.as_os_str();
    if raw.is_empty() || raw.to_string_lossy().contains('\0') {
        return Err(LaunchError::InvalidTargetPath(path.to_path_buf()));
    }
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) | Err(_) => Err(LaunchError::MissingTarget(path.to_path_buf())),
    }
}

/// Validate `launch` at the boundary and dispatch it to `backend` with typed activation.
pub fn launch_app(launch: &Launch, backend: &dyn LaunchBackend) -> Result<(), LaunchError> {
    match launch {
        Launch::Shortcut(path) => {
            validate_file_target(path)?;
            backend.open_shortcut(path)
        }
        Launch::Program { program, args } => {
            validate_file_target(program)?;
            if args.iter().any(|arg| arg.contains('\0')) {
                return Err(LaunchError::InvalidProgramArgs);
            }
            backend.open_program(program, args)
        }
        Launch::AppUserModelId(aumid) => {
            let valid = validate_aumid(aumid)?;
            backend.activate_aumid(valid)
        }
    }
}

/// Launch an application using the host operating system's native backend.
pub fn launch_system_app(launch: &Launch) -> Result<(), LaunchError> {
    launch_app(launch, &SystemLaunchBackend)
}

/// Production OS launch backend using Win32 `ShellExecuteW` and `IApplicationActivationManager`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemLaunchBackend;

impl LaunchBackend for SystemLaunchBackend {
    fn open_shortcut(&self, path: &Path) -> Result<(), LaunchError> {
        #[cfg(windows)]
        {
            win32::shell_execute_open(path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err(LaunchError::UnsupportedPlatform)
        }
    }

    fn open_program(&self, program: &Path, args: &[String]) -> Result<(), LaunchError> {
        #[cfg(windows)]
        {
            win32::launch_program(program, args)
        }
        #[cfg(not(windows))]
        {
            let _ = (program, args);
            Err(LaunchError::UnsupportedPlatform)
        }
    }

    fn activate_aumid(&self, aumid: &str) -> Result<(), LaunchError> {
        #[cfg(windows)]
        {
            win32::activate_packaged_app(aumid)
        }
        #[cfg(not(windows))]
        {
            let _ = aumid;
            Err(LaunchError::UnsupportedPlatform)
        }
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::ptr;

    use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{
        AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
    };
    use windows::core::PCWSTR;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::LaunchError;
    use crate::catalog::ComGuard;

    fn encode_wide_nul(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(super) fn shell_execute_open(path: &Path) -> Result<(), LaunchError> {
        let verb = encode_wide_nul(OsStr::new("open"));
        let file = encode_wide_nul(path.as_os_str());
        // SAFETY: `verb` and `file` are NUL-terminated UTF-16 buffers that outlive the call;
        // null parent HWND, parameters, and working directory are explicitly permitted.
        let result = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result as usize;
        if code > 32 {
            Ok(())
        } else {
            Err(LaunchError::ActivationFailed {
                target: path.display().to_string(),
                detail: format!("ShellExecuteW returned code {code}"),
            })
        }
    }

    pub(super) fn launch_program(program: &Path, args: &[String]) -> Result<(), LaunchError> {
        if args.is_empty() {
            return shell_execute_open(program);
        }
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| LaunchError::ActivationFailed {
                target: program.display().to_string(),
                detail: error.to_string(),
            })
    }

    pub(super) fn activate_packaged_app(aumid: &str) -> Result<(), LaunchError> {
        let _com = ComGuard::init_sta().map_err(|hr| LaunchError::ActivationFailed {
            target: aumid.to_owned(),
            detail: format!("CoInitializeEx failed ({hr})"),
        })?;
        let wide = encode_wide_nul(OsStr::new(aumid));
        // SAFETY: COM is initialized by `_com`; `ApplicationActivationManager` is a documented
        // local-server CLSID exposing `IApplicationActivationManager`.
        let manager: IApplicationActivationManager =
            unsafe { CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER) }
                .map_err(|error| LaunchError::ActivationFailed {
                target: aumid.to_owned(),
                detail: error.to_string(),
            })?;
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 AUMID string and `PCWSTR::null()`
        // passes no activation arguments.
        unsafe { manager.ActivateApplication(PCWSTR(wide.as_ptr()), PCWSTR::null(), AO_NONE) }
            .map(|_pid| ())
            .map_err(|error| LaunchError::ActivationFailed {
                target: aumid.to_owned(),
                detail: error.to_string(),
            })
    }
}
