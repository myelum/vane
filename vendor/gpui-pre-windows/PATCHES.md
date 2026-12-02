# gpui-pre-windows: local VSync-park patch

This directory contains a vendored copy of the `gpui-pre-windows` crate (`0.3.12`), patched into
the workspace via `[patch.crates-io]` in the root `Cargo.toml`.

## Upstream provenance

- **Crate:** `gpui-pre-windows` `0.3.12` (crates.io)
- **Upstream repository:** <https://github.com/zed-industries/zed>
- **Upstream revision:** `d2a4fb6ded7c470be25d1541281da3882495b65b` (from `[package.metadata.gpui-pre]`)
- **License:** Apache-2.0 (see `LICENSE-APACHE` in this directory)

## Patches

Only the minimal idle VSync-park patch is applied:

- `src/vsync_park.rs`, `src/vsync.rs`, `src/platform.rs`, `src/events.rs`, `src/dispatcher.rs`,
  `src/directx_renderer.rs`, `src/window.rs`, `src/gpui_windows.rs`:
  - Parks the `VSyncProvider` background thread on a condvar whenever every window is hidden or
    minimized (indefinite wait, zero periodic wakeups) or whenever all visible windows have been
    idle for 500 ms (250 ms safety-net timeout).
  - Wakes the VSync thread on window registration, window messages (excluding VSync-triggered
    polled `WM_PAINT`), accelerator key downs, main-thread dispatches, frame requests, swap-chain
    presents, drag-drop events, and shutdown.
  - Skips `RedrawWindow` and unnecessary GPU polling when no window is visible, and avoids calling
    `DwmFlush` on the first frame immediately after waking from a park so summon frames present
    without an extra VSync wait.
