# winit, patched for Sailfish OS

This is winit 0.30.12 from crates.io, the version `Cargo.lock` pins, with a fallback to the
`wl_shell` protocol on Wayland.

Sailfish OS's compositor (Lipstick, built on Qt 5.6's QtCompositor) offers no `xdg_wm_base`, only
the older `wl_shell`, so upstream winit can't open a window there. When `xdg_wm_base` isn't offered,
winit now binds `wl_shell` and makes the window a `wl_shell_surface`:

- `types/wl_shell.rs` (new): binding `wl_shell`, a `ShellWindow` enum that wraps either an sctk
  xdg `Window` or a `wl_shell_surface` with the methods winit uses, and its ping/configure handling.
- `state.rs`: `xdg_shell` is optional; `wl_shell` is bound only when it's missing. Configures from
  either shell go through `configure_window`.
- `window/mod.rs`, `window/state.rs`: the window holds a `ShellWindow`. Client-side decorations
  exist only for xdg windows. `wl_shell` doesn't always send a configure, so the first one is
  made up from the output size (fullscreen) or left to the app (0×0).
- `mod.rs`: `make_wid` is `pub(crate)`.
- `types/qt_surface_extension.rs` (new, with `wayland-protocols/qt-surface-extension.xml` and a
  `wayland-scanner` dependency): when the compositor offers Qt's `qt_surface_extension`, each
  `wl_shell` window gets an extended surface, whose `close` event becomes a close request. It's how
  Sailfish closes an app's window; without it the app keeps running after its window is gone.

Everything else, and every compositor that offers `xdg_wm_base`, is unchanged.

**When upgrading eframe/egui** (which brings a newer winit), port these changes to that winit
version or drop Sailfish window support. Diff against the previous commit to see them.
