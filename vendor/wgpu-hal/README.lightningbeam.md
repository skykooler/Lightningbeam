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
- **Storage buffers.** The Xperia X's Adreno reports 4 storage buffers for vertex and fragment
  shaders but 24 for compute, and wgpu takes the smallest for every stage, which is too few for
  Vello. On libhybris the compute limit is used (`adapter.rs`).
- **`i32::MIN`.** Naga writes it as `-2147483648`, which Adreno's compiler rejects as out of
  range, so on libhybris it becomes `(-2147483647 - 1)` before compiling (`device.rs`).
- **Barriers** (all platforms; bugs in wgpu itself). After a pass writes a texture as storage, the
  GL backend added a memory barrier only if it was read-write storage, not write-only, as Vello's
  output and the stage's compute passes are (`command.rs`). Copies and clears after shader writes
  had no barrier bit of their own (`BUFFER_UPDATE`, `TEXTURE_UPDATE`, `queue.rs`).
- **Buffer clears.** On libhybris, a clear copied from the zero buffer wasn't reliably seen by the
  shaders after it, so Vello's allocation counters carried over between renders and every render
  after the first drew nothing. Clears upload zeroes there instead (`queue.rs`).
- **Padded readbacks.** Reading a texture into a buffer whose rows are padded came back with the
  rows packed tightly, so the picture was stretched downwards and its bottom rows blank, as if the
  driver ignored `PACK_ROW_LENGTH` (seen on a floating selection; not yet confirmed directly). On
  libhybris such copies read one row at a time (`queue.rs`).
- **Context lock.** Linking one of Vello's shaders can take Adreno longer than a second while
  another thread waits for the GL context, so on libhybris wgpu waits 30 seconds, not one, before
  deciding it's a deadlock (`egl.rs`).

**When upgrading wgpu** (with eframe/egui), port these changes or drop Sailfish GPU support.
Diff against the previous commit to see them.
