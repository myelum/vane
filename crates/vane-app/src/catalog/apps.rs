//! Installed application discovery, stable-identity deduplication, and background COM cache.
//!
//! Discovers user and common Start Menu `.lnk` shortcuts plus `shell:AppsFolder` packaged
//! AUMIDs on a dedicated COM STA worker thread so the UI and paint threads never run COM or
//! filesystem walks. PATH executables are intentionally omitted (deferred to v0.2).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use vane_core::query::TargetId;
use vane_core::rank::{Candidate, Item, Kind, Launch, Section, Target, rank_candidates};

use super::BackgroundSnapshot;
use super::launch::validate_aumid;

/// Maximum folder nesting depth scanned inside Start Menu `Programs` roots.
pub const MAX_START_MENU_DEPTH: usize = 4;

/// Upper bound on total discovered applications per refresh pass.
pub const MAX_DISCOVERED_APPS: usize = 4_096;

/// Default maximum ranked application rows returned for a query.
pub const DEFAULT_APPS_LIMIT: usize = 60;

/// Origin of a discovered application, ordered by display-name precedence during deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppSource {
    /// Per-user Start Menu `.lnk` shortcut (`%APPDATA%\Microsoft\Windows\Start Menu\Programs`).
    StartMenuUser,
    /// Packaged or shell-registered app enumerated from `shell:AppsFolder`.
    AppsFolder,
    /// Machine-wide Start Menu `.lnk` shortcut (`%PROGRAMDATA%\Microsoft\Windows\Start Menu\Programs`).
    StartMenuCommon,
}

/// Unmerged application entry produced by a discovery pass before stable-identity deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawApp {
    /// Human-readable application title.
    pub name: String,
    /// Secondary subtitle (Start Menu subfolder, publisher, or `"App"`).
    pub detail: String,
    /// Additional hidden search keywords (executable stem, folder, AUMID tokens).
    pub keywords: String,
    /// Typed launch descriptor executed on activation.
    pub launch: Launch,
    /// Optional resolved executable target path (from `.lnk` resolution) used for deduplication.
    pub resolved_target: Option<PathBuf>,
    /// Optional normalized shortcut arguments distinguishing shortcuts to the same binary.
    pub target_args: Option<String>,
    /// Optional packaged `AppUserModelId` for cross-source deduplication.
    pub aumid: Option<String>,
    /// Discovery origin used for deterministic tie-breaking.
    pub source: AppSource,
}

/// Deduplicated installed application cached off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    /// Stable target identifier (`app:<identity>`) preserved across refreshes and scopes.
    pub id: TargetId,
    /// Canonical deduplication key (normalized AUMID, resolved target, or shortcut path).
    pub identity: String,
    /// Display name shown in launcher results.
    pub name: String,
    /// Secondary subtitle text.
    pub detail: String,
    /// Hidden searchable keywords merged from any deduplicated aliases.
    pub keywords: String,
    /// Typed launch target.
    pub launch: Launch,
    /// Winning discovery origin for this application.
    pub source: AppSource,
}

impl AppEntry {
    /// Convert this cached application into a rankable `vane_core::rank::Candidate`.
    #[must_use]
    pub fn to_candidate(&self) -> Candidate {
        Candidate {
            id: self.id.clone(),
            section: Section::Apps,
            kind: Kind::App,
            title: self.name.clone(),
            detail: self.detail.clone(),
            keywords: self.keywords.clone(),
            badge: "App".to_owned(),
            target: Target::App(self.launch.clone()),
        }
    }
}

/// Optional `.lnk` target resolver injected during Start Menu scanning.
pub trait ShortcutResolver {
    /// Resolve a `.lnk` file's target executable path and raw argument string, if readable.
    fn resolve(&self, shortcut: &Path) -> Option<(PathBuf, Option<String>)>;
}

/// No-op shortcut resolver for non-Windows hosts and unit tests without COM.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopShortcutResolver;

impl ShortcutResolver for NoopShortcutResolver {
    fn resolve(&self, _shortcut: &Path) -> Option<(PathBuf, Option<String>)> {
        None
    }
}

/// Background discovery capability producing raw application entries off the UI thread.
pub trait AppDiscoveryBackend: Send + Sync + 'static {
    /// Enumerate installed applications (Start Menu `.lnk` + `shell:AppsFolder`).
    fn discover(&self) -> Vec<RawApp>;
}

/// Compute the canonical stable deduplication identity for a [`RawApp`].
///
/// Prefers validated packaged AUMID, then normalized resolved target path (including
/// normalized arguments when present), and finally normalized shortcut or executable path.
#[must_use]
pub fn stable_identity(raw: &RawApp) -> Option<String> {
    if let Some(aumid) = raw.aumid.as_deref()
        && let Ok(valid) = validate_aumid(aumid.trim())
    {
        return Some(format!("aumid:{}", valid.to_ascii_lowercase()));
    }
    if let Launch::AppUserModelId(aumid) = &raw.launch {
        let valid = validate_aumid(aumid.trim()).ok()?;
        return Some(format!("aumid:{}", valid.to_ascii_lowercase()));
    }
    if let Some(target) = raw.resolved_target.as_deref()
        && !target.as_os_str().is_empty()
    {
        return Some(format_target_identity(target, raw.target_args.as_deref()));
    }
    match &raw.launch {
        Launch::Shortcut(path) if !path.as_os_str().is_empty() => {
            Some(format!("shortcut:{}", normalize_identity_path(path)))
        }
        Launch::Program { program, args } if !program.as_os_str().is_empty() => {
            let joined = (!args.is_empty()).then(|| args.join(" "));
            Some(format_target_identity(program, joined.as_deref()))
        }
        Launch::Shortcut(_) | Launch::Program { .. } | Launch::AppUserModelId(_) => None,
    }
}

/// Deduplicate raw applications by stable identity with deterministic winner selection.
///
/// Entries sharing a canonical identity collapse to one [`AppEntry`]. Distinct applications
/// sharing a display name stay separate with distinct stable [`TargetId`] values.
#[must_use]
pub fn deduplicate_apps(raw: Vec<RawApp>) -> Vec<AppEntry> {
    let mut merged: BTreeMap<String, RawApp> = BTreeMap::new();
    for mut item in raw {
        item.name = item.name.trim().to_owned();
        if item.name.is_empty() || is_uninstaller(&item.name) {
            continue;
        }
        let Some(identity) = stable_identity(&item) else {
            continue;
        };
        if let Some(existing) = merged.get_mut(&identity) {
            merge_duplicate(existing, item);
        } else {
            merged.insert(identity, item);
        }
    }

    let mut entries: Vec<AppEntry> = merged
        .into_iter()
        .map(|(identity, app)| build_app_entry(identity, app))
        .collect();
    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    entries
}

/// Scan a Start Menu `Programs` directory for `.lnk` shortcuts up to [`MAX_START_MENU_DEPTH`].
///
/// Skips directory symlinks/junctions to prevent cycles, ignores uninstallers, and never
/// inspects `%PATH%`.
pub fn scan_start_menu_dir(
    root: &Path,
    source: AppSource,
    resolver: &dyn ShortcutResolver,
    out: &mut Vec<RawApp>,
) {
    let mut shortcuts = Vec::new();
    collect_shortcuts(root, 0, &mut shortcuts);
    shortcuts.sort();

    for path in shortcuts {
        if out.len() >= MAX_DISCOVERED_APPS {
            break;
        }
        let Some(name) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().trim().to_owned())
            .filter(|name| !name.is_empty() && !is_uninstaller(name))
        else {
            continue;
        };
        let folder = relative_folder(root, &path);
        let detail = if folder.is_empty() {
            "App".to_owned()
        } else {
            folder.clone()
        };
        let (resolved_target, target_args) = resolver
            .resolve(&path)
            .map_or((None, None), |(target, args)| (Some(target), args));
        let keywords = shortcut_keywords(&folder, resolved_target.as_deref());
        out.push(RawApp {
            name,
            detail,
            keywords,
            launch: Launch::Shortcut(path),
            resolved_target,
            target_args,
            aumid: None,
            source,
        });
    }
}

/// Production OS discovery backend for Windows Start Menu `.lnk` and `shell:AppsFolder`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemAppDiscovery;

impl AppDiscoveryBackend for SystemAppDiscovery {
    fn discover(&self) -> Vec<RawApp> {
        #[cfg(windows)]
        {
            win32::discover_windows_apps()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }
}

/// Background-cached installed-application catalog backed by a dedicated COM worker thread.
///
/// All snapshot reads (`snapshot`, `candidates`, `find`, `lookup`) operate purely in memory
/// so the UI and paint threads never perform COM or filesystem calls.
pub struct AppCatalog {
    cache: BackgroundSnapshot<AppEntry>,
}

impl AppCatalog {
    /// Start an installed-application catalog backed by [`SystemAppDiscovery`].
    pub fn new() -> io::Result<Self> {
        Self::with_backend(Arc::new(SystemAppDiscovery))
    }

    /// Start an installed-application catalog backed by a custom [`AppDiscoveryBackend`].
    pub fn with_backend(backend: Arc<dyn AppDiscoveryBackend>) -> io::Result<Self> {
        let cache = BackgroundSnapshot::spawn("vane-apps-com", move || {
            deduplicate_apps(backend.discover())
        })?;
        Ok(Self { cache })
    }

    /// Wake the background COM worker to refresh the cached catalog without blocking.
    pub fn request_refresh(&self) {
        self.cache.request_refresh();
    }

    /// Trigger a refresh and wait up to `timeout` for the worker to publish a new snapshot.
    pub fn refresh_blocking(&self, timeout: Duration) -> bool {
        self.cache.refresh_blocking(timeout)
    }

    /// Clone the latest cached snapshot handle in O(1) time without I/O or COM.
    #[must_use]
    pub fn snapshot(&self) -> Arc<[AppEntry]> {
        self.cache.snapshot()
    }

    /// Build rankable `Candidate` rows from the latest cached snapshot.
    #[must_use]
    pub fn candidates(&self) -> Vec<Candidate> {
        self.snapshot().iter().map(AppEntry::to_candidate).collect()
    }

    /// Rank cached applications against `term`, returning at most `limit` rows.
    #[must_use]
    pub fn find(&self, term: &str, limit: usize) -> Vec<Item> {
        let candidates = self.candidates();
        rank_candidates(term, &candidates, &[], limit).apps
    }

    /// Look up one cached application by its stable [`TargetId`].
    #[must_use]
    pub fn lookup(&self, id: &TargetId) -> Option<AppEntry> {
        self.snapshot()
            .iter()
            .find(|entry| &entry.id == id)
            .cloned()
    }
}

fn build_app_entry(identity: String, app: RawApp) -> AppEntry {
    let detail = if app.detail.trim().is_empty() {
        "App".to_owned()
    } else {
        app.detail.trim().to_owned()
    };
    AppEntry {
        id: TargetId::for_app(&identity),
        identity,
        name: app.name,
        detail,
        keywords: app.keywords,
        launch: app.launch,
        source: app.source,
    }
}

fn merge_duplicate(existing: &mut RawApp, candidate: RawApp) {
    if candidate_wins(&candidate, existing) {
        let old = std::mem::replace(existing, candidate);
        existing.keywords = merge_keywords(&existing.keywords, &old.name, &old.keywords);
    } else {
        existing.keywords =
            merge_keywords(&existing.keywords, &candidate.name, &candidate.keywords);
    }
}

fn candidate_wins(candidate: &RawApp, existing: &RawApp) -> bool {
    candidate
        .source
        .cmp(&existing.source)
        .then_with(|| {
            candidate
                .name
                .chars()
                .count()
                .cmp(&existing.name.chars().count())
        })
        .then_with(|| {
            candidate
                .name
                .to_ascii_lowercase()
                .cmp(&existing.name.to_ascii_lowercase())
        })
        .then_with(|| candidate.name.cmp(&existing.name))
        .is_lt()
}

fn merge_keywords(primary: &str, alias_name: &str, alias_keywords: &str) -> String {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for token in primary
        .split_whitespace()
        .chain(alias_name.split_whitespace())
        .chain(alias_keywords.split_whitespace())
    {
        if seen.insert(token.to_ascii_lowercase()) {
            out.push(token);
        }
    }
    out.join(" ")
}

fn format_target_identity(path: &Path, args: Option<&str>) -> String {
    let normalized = normalize_identity_path(path);
    match args.map(str::trim).filter(|text| !text.is_empty()) {
        Some(clean_args) => format!(
            "target:{normalized}|args:{}",
            clean_args.to_ascii_lowercase()
        ),
        None => format!("target:{normalized}"),
    }
}

fn normalize_identity_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("//?/").unwrap_or(&raw);
    stripped.trim_end_matches('/').to_ascii_lowercase()
}

fn is_uninstaller(name: &str) -> bool {
    name.to_ascii_lowercase().contains("uninstall")
}

fn collect_shortcuts(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_DISCOVERED_APPS {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() && depth < MAX_START_MENU_DEPTH {
            collect_shortcuts(&path, depth + 1, out);
        } else if file_type.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
}

fn relative_folder(root: &Path, file: &Path) -> String {
    file.parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .map(|rel| rel.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn shortcut_keywords(folder: &str, target: Option<&Path>) -> String {
    let mut parts = Vec::new();
    if !folder.is_empty() {
        parts.push(folder.to_owned());
    }
    if let Some(stem) = target
        .and_then(|path| path.file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
    {
        parts.push(stem);
    }
    parts.join(" ")
}

#[cfg(windows)]
mod win32 {
    use std::ffi::{OsStr, OsString, c_void};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    use vane_core::rank::Launch;
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2, IShellLinkW,
        KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN_NORMALDISPLAY, SLGP_RAWPATH, ShellLink,
    };
    use windows::core::{Interface, PCWSTR, PWSTR};

    use super::{
        AppSource, MAX_DISCOVERED_APPS, RawApp, ShortcutResolver, is_uninstaller,
        scan_start_menu_dir,
    };
    use crate::catalog::ComGuard;
    use crate::catalog::launch::validate_aumid;

    const MAX_LINK_CHARS: usize = 1_024;
    const APPS_FOLDER_BATCH: usize = 32;

    /// RAII wrapper freeing COM heap strings allocated by Shell APIs.
    struct CoTaskMemWide(PWSTR);

    impl CoTaskMemWide {
        fn into_string(self) -> Option<String> {
            if self.0.is_null() {
                return None;
            }
            // SAFETY: Non-null `PWSTR` returned by Shell APIs is NUL-terminated UTF-16.
            unsafe { self.0.to_string().ok() }
        }
    }

    impl Drop for CoTaskMemWide {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer was allocated by the COM task allocator.
                unsafe {
                    CoTaskMemFree(Some(self.0.0.cast::<c_void>()));
                }
            }
        }
    }

    struct ComShortcutResolver;

    impl ShortcutResolver for ComShortcutResolver {
        fn resolve(&self, shortcut: &Path) -> Option<(PathBuf, Option<String>)> {
            resolve_lnk_target(shortcut)
        }
    }

    pub(super) fn discover_windows_apps() -> Vec<RawApp> {
        let Ok(_com) = ComGuard::init_sta() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let resolver = ComShortcutResolver;
        for (env_name, source) in [
            ("APPDATA", AppSource::StartMenuUser),
            ("PROGRAMDATA", AppSource::StartMenuCommon),
        ] {
            if let Some(base) = std::env::var_os(env_name) {
                let root = Path::new(&base).join(r"Microsoft\Windows\Start Menu\Programs");
                scan_start_menu_dir(&root, source, &resolver, &mut out);
            }
        }
        collect_apps_folder(&mut out);
        out
    }

    fn resolve_lnk_target(shortcut: &Path) -> Option<(PathBuf, Option<String>)> {
        // SAFETY: COM is initialized on this worker thread; `ShellLink` is in-proc.
        let link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        let wide: Vec<u16> = shortcut
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated and outlives `IPersistFile::Load`.
        unsafe { persist.Load(PCWSTR(wide.as_ptr()), STGM_READ) }.ok()?;

        let mut path_buf = vec![0u16; MAX_LINK_CHARS];
        let mut find_data = WIN32_FIND_DATAW::default();
        // SAFETY: `path_buf` and `find_data` are valid writable buffers for `GetPath`.
        unsafe {
            link.GetPath(
                &mut path_buf,
                &raw mut find_data,
                u32::try_from(SLGP_RAWPATH.0).unwrap_or(0),
            )
        }
        .ok()?;
        let path_len = nul_prefix_len(&path_buf);
        if path_len == 0 {
            return None;
        }
        let target = PathBuf::from(OsString::from_wide(&path_buf[..path_len]));

        let mut args_buf = vec![0u16; MAX_LINK_CHARS];
        // SAFETY: `args_buf` is a valid writable UTF-16 slice.
        let args = unsafe { link.GetArguments(&mut args_buf) }
            .ok()
            .and_then(|()| {
                let text = String::from_utf16_lossy(&args_buf[..nul_prefix_len(&args_buf)]);
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
        Some((target, args))
    }

    fn nul_prefix_len(buf: &[u16]) -> usize {
        buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len())
    }

    fn collect_apps_folder(out: &mut Vec<RawApp>) {
        // SAFETY: COM is initialized; `FOLDERID_AppsFolder` is a constant known folder GUID.
        let Ok(folder) = (unsafe {
            SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)
        }) else {
            return;
        };
        // SAFETY: `folder` is a valid `IShellItem` and `BHID_EnumItems` enumerates children.
        let Ok(enumerator) =
            (unsafe { folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) })
        else {
            return;
        };

        let mut batch: [Option<IShellItem>; APPS_FOLDER_BATCH] = std::array::from_fn(|_| None);
        while out.len() < MAX_DISCOVERED_APPS {
            let mut fetched = 0u32;
            // SAFETY: `batch` holds initialized `Option<IShellItem>` slots and `fetched` is valid.
            let step = unsafe { enumerator.Next(&mut batch, Some(&raw mut fetched)) };
            let count = usize::try_from(fetched).unwrap_or(0).min(batch.len());
            if count == 0 {
                break;
            }
            drain_apps_batch(&mut batch[..count], out);
            if step.is_err() {
                break;
            }
        }
    }

    fn drain_apps_batch(slots: &mut [Option<IShellItem>], out: &mut Vec<RawApp>) {
        for slot in slots {
            if out.len() >= MAX_DISCOVERED_APPS {
                break;
            }
            if let Some(item) = slot.take()
                && let Some(app) = read_apps_folder_item(&item)
            {
                out.push(app);
            }
        }
    }

    fn read_apps_folder_item(item: &IShellItem) -> Option<RawApp> {
        let item2: IShellItem2 = item.cast().ok()?;
        // SAFETY: `GetDisplayName` allocates COM task memory freed by `CoTaskMemWide`.
        let name = CoTaskMemWide(unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }.ok()?)
            .into_string()?
            .trim()
            .to_owned();
        if name.is_empty() || is_uninstaller(&name) {
            return None;
        }
        // SAFETY: `GetString` allocates COM task memory freed by `CoTaskMemWide`.
        let raw_aumid =
            CoTaskMemWide(unsafe { item2.GetString(&PKEY_AppUserModel_ID) }.ok()?).into_string()?;
        let trimmed = raw_aumid.trim();
        if !trimmed.contains('!') || validate_aumid(trimmed).is_err() {
            return None;
        }
        let aumid = trimmed.to_owned();
        let keywords = OsStr::new(&aumid)
            .to_string_lossy()
            .replace(['!', '.', '_'], " ");
        Some(RawApp {
            name,
            detail: "App".to_owned(),
            keywords,
            launch: Launch::AppUserModelId(aumid.clone()),
            resolved_target: None,
            target_args: None,
            aumid: Some(aumid),
            source: AppSource::AppsFolder,
        })
    }
}
