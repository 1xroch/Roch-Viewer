# Patched library

A copy of a published crate with one small fix, used through `[patch.crates-io]` in
`Cargo.toml`.

| Folder | Crate | Changed file |
|---|---|---|
| `winit` | winit 0.30.13 (Apache-2.0) | `src/platform_impl/linux/wayland/seat/pointer/mod.rs` |

**Why.** On Wayland, when the last mouse goes away (a KVM switch, an unplugged receiver) while one of
its events is still queued, winit looks up data on a pointer object that no longer exists and
panics, which closes the program. The fix: `pointer_frame` ignores an event whose pointer has no data.

**What was left out.** winit's `docs` folder (images for its web documentation), and the files cargo
adds to a published crate (`Cargo.lock`, `Cargo.toml.orig`, `.cargo_vcs_info.json`).

**To remove them.** Once a release of winit has the fix, delete its folder and its line under
`[patch.crates-io]`, then run `cargo update -p winit`.
