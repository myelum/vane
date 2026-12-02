//! Shared action dispatcher for Enter, shortcuts, and the action drawer.
//!
//! Routes validated [`ActionRequest`] payloads into application launch (`catalog::launch`),
//! live-revalidated window focus switching (`catalog::windows` + `host::focus`), native
//! file/folder open & reveal, and audited clipboard writing (`clipboard`). Never runs on the UI thread.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use vane_core::actions::{ActionId, ActionRequest, ActionTarget};
use vane_core::query::Command;
use vane_core::rank::{Launch, Target};
use vane_core::verbatim::{display_text, shell_path};

use crate::catalog::launch::{LaunchBackend, LaunchError, SystemLaunchBackend, launch_app};
use crate::catalog::windows::{SwitchError, WindowCatalog};
use crate::clipboard::{ClipboardError, ClipboardWriter, SystemClipboard};

/// Typed error returned when an action request is invalid or fails at the OS boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DispatchError {
    /// Requested action is not permitted for the target's kind or payload.
    #[error("action {action:?} is not valid for target")]
    InvalidActionForTarget {
        /// Rejected action identifier.
        action: ActionId,
    },
    /// Action required a filesystem path, but the target carries none.
    #[error("action requires a filesystem path")]
    MissingPath,
    /// Target filesystem path does not exist on disk.
    #[error("target path does not exist: {}", .0.display())]
    MissingTarget(PathBuf),
    /// Target path is empty or contains an embedded NUL character.
    #[error("target path is invalid: {}", .0.display())]
    InvalidPath(PathBuf),
    /// Application launch failed.
    #[error(transparent)]
    Launch(#[from] LaunchError),
    /// Open-window switch failed or was rejected by live identity revalidation.
    #[error(transparent)]
    WindowSwitch(#[from] SwitchError),
    /// Clipboard write failed.
    #[error(transparent)]
    Clipboard(#[from] ClipboardError),
    /// OS shell open or reveal failed.
    #[error("failed to open {}: {detail}", path.display())]
    OpenFailed {
        /// Path that failed to open or reveal.
        path: PathBuf,
        /// OS diagnostic detail.
        detail: String,
    },
    /// Native OS file open/reveal is unavailable on this host platform.
    #[error("native file open/reveal is unsupported on this platform")]
    UnsupportedPlatform,
}

/// Successful post-dispatch instruction for the resident host controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// Action opened or activated an external target; hide the launcher.
    Dismiss,
    /// Action wrote a payload to the clipboard; surface a localized confirmation notice.
    Copied {
        /// Fluent localization message key for the footer notice.
        notice_l10n_key: &'static str,
    },
    /// Action requested a built-in launcher command.
    Command(Command),
}

/// Platform capability boundary for opening a path or revealing it in its containing folder.
pub trait ShellOpenBackend: Send + Sync + 'static {
    /// Open a validated existing file or folder in its default OS handler.
    fn open_path(&self, path: &Path) -> Result<(), DispatchError>;

    /// Open the containing folder and select `path` when supported by the OS.
    fn reveal_path(&self, path: &Path) -> Result<(), DispatchError>;
}

/// Production Windows shell open/reveal backend backed by `ShellExecuteW` and `SHOpenFolderAndSelectItems`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemShellOpenBackend;

impl ShellOpenBackend for SystemShellOpenBackend {
    fn open_path(&self, path: &Path) -> Result<(), DispatchError> {
        #[cfg(windows)]
        {
            win32::shell_execute_open(path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err(DispatchError::UnsupportedPlatform)
        }
    }

    fn reveal_path(&self, path: &Path) -> Result<(), DispatchError> {
        #[cfg(windows)]
        {
            win32::reveal_in_folder(path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err(DispatchError::UnsupportedPlatform)
        }
    }
}

/// Shared action dispatcher serving Enter, shortcuts, and the action drawer.
pub struct ActionDispatcher {
    launch: Arc<dyn LaunchBackend>,
    shell: Arc<dyn ShellOpenBackend>,
    clipboard: Arc<dyn ClipboardWriter>,
    windows: Option<Arc<WindowCatalog>>,
}

impl ActionDispatcher {
    /// Build a dispatcher wired to production OS backends and an optional live [`WindowCatalog`].
    #[must_use]
    pub fn system(windows: Option<Arc<WindowCatalog>>) -> Self {
        Self {
            launch: Arc::new(SystemLaunchBackend),
            shell: Arc::new(SystemShellOpenBackend),
            clipboard: Arc::new(SystemClipboard),
            windows,
        }
    }

    /// Build a dispatcher backed by explicit capability implementations (for tests or composition).
    #[must_use]
    pub fn with_backends(
        launch: Arc<dyn LaunchBackend>,
        shell: Arc<dyn ShellOpenBackend>,
        clipboard: Arc<dyn ClipboardWriter>,
        windows: Option<Arc<WindowCatalog>>,
    ) -> Self {
        Self {
            launch,
            shell,
            clipboard,
            windows,
        }
    }

    /// Validate and execute one [`ActionRequest`].
    pub fn dispatch(&self, request: &ActionRequest) -> Result<DispatchOutcome, DispatchError> {
        if !request.target.is_action_valid(request.action) {
            return Err(DispatchError::InvalidActionForTarget {
                action: request.action,
            });
        }
        match &request.target {
            ActionTarget::Answer(answer) => self.dispatch_answer(request.action, answer),
            ActionTarget::Item {
                id, title, target, ..
            } => self.dispatch_item(request.action, id, title, target),
        }
    }

    fn dispatch_answer(
        &self,
        action: ActionId,
        answer: &vane_core::instant::Answer,
    ) -> Result<DispatchOutcome, DispatchError> {
        match action {
            ActionId::CopyAnswer => {
                self.clipboard.write_text(&answer.copy)?;
                Ok(DispatchOutcome::Copied {
                    notice_l10n_key: "answer-copied",
                })
            }
            ActionId::CopyEquation => {
                let equation = format!("{} = {}", answer.input, answer.result);
                self.clipboard.write_text(&equation)?;
                Ok(DispatchOutcome::Copied {
                    notice_l10n_key: "action-copied-equation",
                })
            }
            _ => Err(DispatchError::InvalidActionForTarget { action }),
        }
    }

    fn dispatch_item(
        &self,
        action: ActionId,
        id: &vane_core::query::TargetId,
        title: &str,
        target: &Target,
    ) -> Result<DispatchOutcome, DispatchError> {
        match action {
            ActionId::Open => self.dispatch_open(target),
            ActionId::Launch => self.dispatch_launch(target),
            ActionId::SwitchWindow => self.dispatch_switch_window(id, target),
            ActionId::RunCommand => match target {
                Target::Command(cmd) => Ok(DispatchOutcome::Command(*cmd)),
                _ => Err(DispatchError::InvalidActionForTarget { action }),
            },
            ActionId::RevealInFolder => self.dispatch_reveal(target),
            ActionId::CopyPath => self.dispatch_copy_path(target),
            ActionId::CopyFile => self.dispatch_copy_file(target),
            ActionId::CopyLine => self.dispatch_copy_line(target),
            ActionId::CopyTitle => {
                self.clipboard.write_text(title)?;
                Ok(DispatchOutcome::Copied {
                    notice_l10n_key: "action-copied-title",
                })
            }
            ActionId::CopyAnswer | ActionId::CopyEquation => {
                Err(DispatchError::InvalidActionForTarget { action })
            }
        }
    }

    fn dispatch_open(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let path = extract_path(target).ok_or(DispatchError::MissingPath)?;
        validate_existing_path(path)?;
        self.shell.open_path(&shell_path(path))?;
        Ok(DispatchOutcome::Dismiss)
    }

    fn dispatch_launch(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let Target::App(launch) = target else {
            return Err(DispatchError::InvalidActionForTarget {
                action: ActionId::Launch,
            });
        };
        launch_app(launch, self.launch.as_ref())?;
        Ok(DispatchOutcome::Dismiss)
    }

    fn dispatch_switch_window(
        &self,
        id: &vane_core::query::TargetId,
        target: &Target,
    ) -> Result<DispatchOutcome, DispatchError> {
        let Target::Window(window_target) = target else {
            return Err(DispatchError::InvalidActionForTarget {
                action: ActionId::SwitchWindow,
            });
        };
        let Some(catalog) = &self.windows else {
            return Err(DispatchError::WindowSwitch(SwitchError::UnknownTarget(
                id.clone(),
            )));
        };
        catalog.switch_target(window_target)?;
        Ok(DispatchOutcome::Dismiss)
    }

    fn dispatch_reveal(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let path = extract_path(target).ok_or(DispatchError::MissingPath)?;
        validate_existing_path(path)?;
        self.shell.reveal_path(&shell_path(path))?;
        Ok(DispatchOutcome::Dismiss)
    }

    fn dispatch_copy_path(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let path = extract_path(target).ok_or(DispatchError::MissingPath)?;
        validate_path_syntax(path)?;
        self.clipboard.write_text(&display_text(path))?;
        Ok(DispatchOutcome::Copied {
            notice_l10n_key: "action-copied-path",
        })
    }

    fn dispatch_copy_file(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let Target::Path(path) = target else {
            return Err(DispatchError::InvalidActionForTarget {
                action: ActionId::CopyFile,
            });
        };
        validate_path_syntax(path)?;
        self.clipboard.write_files(std::slice::from_ref(path))?;
        Ok(DispatchOutcome::Copied {
            notice_l10n_key: "action-copied-file",
        })
    }

    fn dispatch_copy_line(&self, target: &Target) -> Result<DispatchOutcome, DispatchError> {
        let Target::Line { text, .. } = target else {
            return Err(DispatchError::InvalidActionForTarget {
                action: ActionId::CopyLine,
            });
        };
        self.clipboard.write_text(text)?;
        Ok(DispatchOutcome::Copied {
            notice_l10n_key: "action-copied-line",
        })
    }
}

fn extract_path(target: &Target) -> Option<&Path> {
    match target {
        Target::Path(path) | Target::Line { path, .. } => Some(path.as_path()),
        Target::App(Launch::Shortcut(path)) => Some(path.as_path()),
        Target::App(Launch::Program { program, .. }) => program
            .parent()
            .is_some_and(|folder| !folder.as_os_str().is_empty())
            .then_some(program.as_path()),
        Target::App(Launch::AppUserModelId(_)) | Target::Window(_) | Target::Command(_) => None,
    }
}

fn validate_path_syntax(path: &Path) -> Result<(), DispatchError> {
    let raw = path.as_os_str();
    if raw.is_empty() || raw.to_string_lossy().contains('\0') {
        return Err(DispatchError::InvalidPath(path.to_path_buf()));
    }
    Ok(())
}

fn validate_existing_path(path: &Path) -> Result<(), DispatchError> {
    validate_path_syntax(path)?;
    fs::metadata(path)
        .map(|_| ())
        .map_err(|_| DispatchError::MissingTarget(path.to_path_buf()))
}

#[cfg(windows)]
mod win32 {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{
        ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::DispatchError;
    use crate::catalog::ComGuard;

    fn encode_wide_nul(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// RAII wrapper freeing a shell `ITEMIDLIST` allocated by `ILCreateFromPathW`.
    struct OwnedPidl(*mut ITEMIDLIST);

    impl Drop for OwnedPidl {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `ILCreateFromPathW` and is freed once.
                unsafe {
                    ILFree(self.0.cast_const());
                }
            }
        }
    }

    pub(super) fn shell_execute_open(path: &Path) -> Result<(), DispatchError> {
        let verb = encode_wide_nul(OsStr::new("open"));
        let file = encode_wide_nul(path.as_os_str());
        // SAFETY: `verb` and `file` are NUL-terminated UTF-16 buffers outliving the call;
        // null parent HWND, parameters, and working directory are documented as valid.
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
            Err(DispatchError::OpenFailed {
                path: path.to_path_buf(),
                detail: format!("ShellExecuteW returned code {code}"),
            })
        }
    }

    pub(super) fn reveal_in_folder(path: &Path) -> Result<(), DispatchError> {
        let _com = ComGuard::init_sta().map_err(|hr| DispatchError::OpenFailed {
            path: path.to_path_buf(),
            detail: format!("CoInitializeEx failed ({hr})"),
        })?;
        let wide = encode_wide_nul(path.as_os_str());
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path string.
        let raw_pidl = unsafe { ILCreateFromPathW(wide.as_ptr()) };
        if !raw_pidl.is_null() {
            let pidl = OwnedPidl(raw_pidl);
            // SAFETY: COM is initialized by `_com`; `pidl.0` is a valid full ITEMIDLIST, and
            // `cidl = 0, apidl = null` is the documented form to open the parent folder and select it.
            let hr = unsafe { SHOpenFolderAndSelectItems(pidl.0.cast_const(), 0, ptr::null(), 0) };
            if hr >= 0 {
                return Ok(());
            }
        }
        let fallback = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(path);
        shell_execute_open(fallback)
    }
}
