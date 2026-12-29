# vello_shaders, patched

This is `vello_shaders` from Vello commit `80924476` (December 2025), the commit `Cargo.lock`
pins, with one upstream fix backported: [linebender/vello#1817](https://github.com/linebender/vello/pull/1817),
"Branch with if instead of select in prefix-sum lookups".

Six prefix-sum lookups in `backdrop_dyn`, `coarse`, `fine` and `tile_alloc` read `array[ix - 1]`
even when `ix` is 0 and then discarded the value. The index wraps to a wild address. Vello runs its
shaders without bounds checks, so on iPhone (and, upstream found, on Mali GPUs) this page-faults the
GPU and the app freezes as soon as the stage draws a vector path or text.

A second change is ours, for Sailfish OS: `path_count_setup` and `path_tiling_setup` ask for at
least one workgroup for the indirect dispatches they set up, rather than none when a scene has no
line segments (an empty scene, or shapes all off-screen). After an indirect dispatch of zero
workgroups, Adreno's GLES driver (Xperia X, through libhybris) left the render's output untouched,
so a stale texture covered the stage. The stages they dispatch skip indices past their counts, so
the extra workgroup does nothing. The failure branches still dispatch none. `gpu_selftest.rs` in
the editor checks this ("overlay off-screen").

The other changes from upstream are the six lookups in `shader/` and `Cargo.toml`, which no longer
inherits from Vello's workspace.

**Remove this copy** when upgrading to Vello 0.12.1 or later, which includes the first fix, unless
Sailfish still needs the second (re-test with the self-test, or keep a copy with just that). That release
needs wgpu 30, so it comes with upgrading eframe/egui (0.36 or later; 0.38.1 is current) and
rebasing the egui fork. Then delete the `[patch]` entry for `vello_shaders` in
`lightningbeam-ui/Cargo.toml`.
