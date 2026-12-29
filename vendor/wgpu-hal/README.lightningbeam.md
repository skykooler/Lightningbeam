# wgpu-hal, patched for Sailfish OS

This is wgpu-hal 27.0.4 from crates.io, the version `Cargo.lock` pins, changed so its GLES backend
works with libhybris, the layer Sailfish OS uses to run Android's GPU drivers. All changes are in
`src/gles/` and apply only when `libhybris-common.so.1` can be loaded (`is_libhybris()` in
`mod.rs`), so other platforms are unchanged.

- **EGL 1.4.** libhybris offers EGL 1.4, so the Wayland display comes from `eglGetDisplay` rather
  than `eglGetPlatformDisplay`, which needs EGL 1.5 (`egl.rs`).
- **One display per process.** libhybris maps every EGL display to Android's single display, so
  the first one wins, and wgpu's usual surfaceless display then breaks the Wayland one. On
  libhybris the instance waits and sets up EGL with the first Wayland window's display
  (`Instance::inner` is optional until then; no adapters are listed before).
- **GL functions.** Pointers from `eglGetProcAddress` crash for extension functions, and Android
  returns stubs for names that don't exist. GL functions are looked up only in `libGLESv2.so.2`
  (kept loaded), and extensions that need other functions are hidden
  (`LIBHYBRIS_UNUSABLE_EXTENSIONS`). Debug labels and debug output are off for the same reason.

**When upgrading wgpu** (with eframe/egui), port these changes or drop Sailfish GPU support.
Diff against the previous commit to see them.
