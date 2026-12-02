# Vane UI localization strings (en-US)

# Search header placeholders
search-placeholder-all = Search files, apps, windows, or calculate...
search-placeholder-files = Search files and folders...
search-placeholder-apps = Search installed apps...
search-placeholder-content = Search text inside files...
search-placeholder-windows = Switch open windows...
search-placeholder-actions = Run quick actions...

# Header controls and accessibility labels
search-clear = Clear search
scope-remove-filter = Remove active scope filter

# Status indicators
status-ready = Ready
status-searching = Searching...
status-index-ready = Index · { $count } files
status-index-building = Indexing · { $percent }%
status-offline = Local only

# Scope tabs
scope-all = All
scope-files = Files
scope-apps = Apps
scope-content = Content
scope-windows = Windows
scope-actions = Actions

# Result sections
section-recent = Recent
section-apps = Apps
section-folders = Folders
section-files = Files
section-content = Content
section-windows = Windows
section-actions = Actions
section-content-summary = { $hits } matches in { $files } files
section-content-summary-truncated = { $hits }+ matches in { $files } files

# Instant answer card
answer-kind-math = Calculator
answer-kind-units = Conversion
answer-copy-hint = Enter to copy
answer-superseded-hint = Updating...
answer-alt-hex = Hex
answer-alt-binary = Bin
answer-copied = Copied result

# Empty states
empty-browse-title = Type to search or calculate
empty-browse-hint = Try a filename, an app, = 1920 * 1080 / 16, or rg: text
empty-no-results-title = No matching results
empty-no-results-hint = Try fewer words or switch to another scope

# Footer keyboard hints
hint-enter-open = Open
hint-enter-copy = Copy
hint-navigate = Move
hint-escape-clear = Clear
hint-escape-hide = Hide
key-enter = Enter
key-arrows = ↑↓
key-esc = Esc

# Resident summon and global shortcut notices
hotkey-fallback = Alt+Space is in use — using { $shortcut }
hotkey-unavailable = Global shortcut unavailable — Alt+Space and Ctrl+Alt+Space are in use
focus-denied = Could not bring Vane to the front

# Precision Split preview pane
preview-region-label = Selected result preview
preview-empty-title = Select a result to inspect
preview-empty-hint = Text files, content matches, folders, and details appear here
preview-loading = Loading preview...
preview-truncated = Preview capped at 16 KiB
preview-more-items = + { $count } more items
preview-show = Preview
preview-hide = Results
preview-toggle-aria = Toggle preview pane
key-preview = Ctrl+P

# Preview notices
preview-empty-file = Empty file
preview-empty-folder = Empty folder
preview-binary-file = Binary file — text preview unavailable
preview-image-deferred = Image file — thumbnails arrive in v0.2
preview-cloud-placeholder = Cloud-only file — skipped to avoid downloading
preview-symlink-skipped = Symbolic link or reparse point — metadata only
preview-no-access = Permission denied
preview-missing = File or folder no longer exists

# Preview metadata labels
preview-meta-type = Type
preview-meta-line = Line
preview-meta-size = Size
preview-meta-items = Items
preview-meta-modified = Modified
preview-meta-location = Location
preview-meta-runs = Runs
preview-meta-where = Where
preview-meta-expression = Input

# Preview item kind labels
preview-kind-file = File
preview-kind-ext = { $ext } file
preview-kind-folder = Folder
preview-kind-image = Image
preview-kind-image-ext = { $ext } image
preview-kind-app = App
preview-kind-window = Window
preview-kind-action = Action
preview-line-number = Line { $line }

# Action drawer and typed action labels
drawer-title = Actions
drawer-toggle-aria = Toggle actions drawer
action-open = Open
action-launch = Launch
action-switch-window = Switch to window
action-run-command = Run command
action-copy-answer = Copy result
action-copy-equation = Copy equation
action-reveal-folder = Open containing folder
action-copy-path = Copy path
action-copy-file = Copy file
action-copy-folder = Copy folder
action-copy-line = Copy line
action-copy-title = Copy title
action-copied-equation = Copied equation
action-copied-path = Copied path
action-copied-file = Copied file to clipboard
action-copied-line = Copied line
action-copied-title = Copied title
action-dispatch-busy = Action queue is busy — try again
action-failed-clipboard = Could not write to clipboard
action-failed-window-stale = Window is no longer available
action-failed-missing-target = File or folder no longer exists
action-failed-launch = Could not launch application
action-failed-open = Could not open target
action-failed-generic = Action could not be completed
action-command-unsupported = This command is not available yet
action-command-rescan = Refreshing local files, apps, and windows
action-command-theme = Theme updated
action-command-glass = Window backdrop updated
action-command-motion = Motion preference updated
action-command-reconnect = Refreshed index connection
hint-actions = Actions
hint-escape-close = Close
hint-enter-run = Run
key-tab = Tab
key-shift-enter = Shift+Enter
key-copy-path = Ctrl+Shift+C
key-copy-file = Ctrl+Shift+F

# Settings Workbench entry and frame
panel-open-settings = Open Vane Settings
workbench-title = Vane Settings
workbench-subtitle = Configure appearance, global shortcut, providers, and index status
workbench-titlebar-minimize = Minimize
workbench-titlebar-maximize = Maximize
workbench-titlebar-restore = Restore
workbench-titlebar-close = Close
workbench-rail-all = All Settings
workbench-rail-appearance = Appearance
workbench-rail-hotkey = Shortcut
workbench-rail-providers = Providers
workbench-rail-index = Index

# Workbench: Theme & Motion card
workbench-card-theme-title = Appearance
workbench-card-theme-desc = Deep Water neutrals with Vane amber accents. System mode follows your OS polarity live.
workbench-theme-system = System
workbench-theme-light = Light
workbench-theme-dark = Dark
workbench-theme-active-light = Active: Deep Water Light
workbench-theme-active-dark = Active: Deep Water Dark
workbench-reduce-motion-label = Reduce motion
workbench-reduce-motion-hint = Replace entrance transitions with instant state changes
workbench-reduce-motion-os-note = Forced on by operating-system reduced motion settings
workbench-high-contrast-note = High Contrast mode is active in your operating system

# Workbench: Backdrop card
workbench-card-backdrop-title = Window Backdrop
workbench-card-backdrop-desc = Choose native glass material or solid matte surfaces.
workbench-backdrop-acrylic = Acrylic
workbench-backdrop-mica = Mica
workbench-backdrop-mica-alt = Mica Alt
workbench-backdrop-opaque = Matte
workbench-backdrop-forced-high-contrast = Matte surfaces are active because operating-system High Contrast mode is enabled.
workbench-backdrop-forced-transparency = Matte surfaces are active because operating-system transparency effects are disabled.
workbench-backdrop-forced-unsupported = Matte surfaces are active because desktop glass composition is unavailable.

# Workbench: Hotkey rebind card
workbench-card-hotkey-title = Global Shortcut
workbench-card-hotkey-desc = Summon Vane from any app. Rebinds register the new shortcut before retiring the current one.
workbench-hotkey-current = Active shortcut
workbench-hotkey-unavailable = Unavailable
workbench-hotkey-placeholder = Custom chord (e.g. Ctrl+Alt+Space)
workbench-hotkey-apply = Apply
workbench-hotkey-saved = Shortcut updated to { $active }
workbench-hotkey-failed = Could not bind { $attempted } ({ $detail }) — kept { $kept } active
workbench-hotkey-failed-none = Could not bind { $attempted } ({ $detail }) — no global shortcut is active

# Workbench: Providers card
workbench-card-providers-title = Search Providers
workbench-card-providers-desc = Choose which sources participate in Vane search results.
workbench-provider-index = File index service
workbench-provider-index-hint = Instant indexed file lookup when the local service is online
workbench-provider-files = Local folders
workbench-provider-files-hint = Bounded local fallback search inside approved roots
workbench-provider-apps = Installed apps
workbench-provider-apps-hint = Start Menu shortcuts and desktop applications
workbench-provider-windows = Open windows
workbench-provider-windows-hint = Switch directly to visible top-level windows
workbench-provider-calculator = Calculator and units
workbench-provider-calculator-hint = Inline math expressions and unit conversions
workbench-provider-content = Content search (rg:)
workbench-provider-content-hint = Fast in-process text search across local files

# Workbench: Index status card
workbench-card-index-title = Index Status
workbench-card-index-desc = Read-only connection to the local file index service.
workbench-index-checking = Checking index status...
workbench-index-online = Online · { $files } indexed files
workbench-index-building = Online · { $files } files (building { $percent }%)
workbench-index-unknown-revision = Connected using a newer index service protocol revision
workbench-index-busy = Index busy — retrying shortly
workbench-index-busy-detail = All shared index service connections are temporarily in use.
workbench-index-degraded = Local folders only — index degraded ({ $volumes } volume error)
workbench-index-offline = Local folders only — index offline
workbench-index-account-unavailable = Index not available for this account
workbench-index-local-roots = Searching { $roots } local folder roots while index is unavailable
workbench-index-refresh = Refresh status

# Workbench: Corrupt settings recovery banner & errors
workbench-corrupt-title = Settings file could not be loaded
workbench-corrupt-detail = Kept original copy as { $backup } ({ $reason }). Defaults are active until you save.
workbench-corrupt-recover = Reset and save defaults
workbench-persist-error = Could not save settings: { $detail }
workbench-state-on = On
workbench-state-off = Off

# Localized settings and hotkey error details
hotkey-err-empty = shortcut cannot be empty
hotkey-err-missing-modifier = include at least one modifier key
hotkey-err-missing-key = include a trigger key
hotkey-err-duplicate-modifier = duplicate modifier { $token }
hotkey-err-multiple-keys = use only one trigger key
hotkey-err-unknown-token = unrecognized key { $token }
hotkey-err-already-registered = already in use by another app
hotkey-err-invalid-binding = invalid or reserved shortcut
hotkey-err-listener-unavailable = global shortcut listener is unavailable
hotkey-err-os = system rejected shortcut (code { $code })
settings-err-unsupported-schema = unsupported settings schema version { $version }
settings-err-invalid = invalid settings values
settings-err-missing-parent = settings folder is unavailable
settings-err-serialize = could not encode settings
settings-err-replace-preserved-both = file replace was interrupted; both copies were kept
settings-err-replace-failed = could not replace settings file (code { $code })
settings-err-io = file system error while accessing settings
settings-err-save-locked = original launch.toml could not be read or backed up; saving is disabled to avoid overwriting it
