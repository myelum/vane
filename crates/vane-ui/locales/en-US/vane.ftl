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
hint-actions = Actions
hint-escape-close = Close
hint-enter-run = Run
key-tab = Tab
key-shift-enter = Shift+Enter
key-copy-path = Ctrl+Shift+C
key-copy-file = Ctrl+Shift+F
