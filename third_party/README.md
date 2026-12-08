# Vendored third-party crates

## fontique 0.11.1 (`fontique/`, `fontique.patch`)

Unmodified fontique 0.11.1 from crates.io (Apache-2.0 OR MIT, licence files kept), plus
`fontique.patch`, wired in through `[patch.crates-io]` in the root `Cargo.toml`.

**Why.** On Linux, `fontique::Collection::new` resolved every generic family (`serif`,
`sans-serif`, `monospace`, …) up front: one `FcFontSort` plus an `FcFontRenderPrepare` per
returned font, for each of the 8 names. With ~1,350 system fonts that was 95–170 ms of CPU on
the UI thread at startup, inside Slint's backend selection, although Slint only asks for one or
two of them. The patch resolves a generic family the first time it is requested and caches it.
The resolved lists are the same as before (checked by dumping every generic family with both
versions). Other backends are unchanged; they get a no-op `resolve_generic_family`.

The patch also has one Haul-local hunk, not meant for upstream: `deprecated = "allow"` in
`Cargo.toml`, because a path dependency's warnings are not capped like a registry crate's and
this release uses an API that parlance 0.1.1 deprecated (161 warnings on every build).

**Upgrading Slint/fontique.**

1. If the new fontique (linebender/parley) resolves generic families lazily itself, delete
   `third_party/fontique*`, this section, and the `[patch.crates-io]` entry. That is the goal.
2. If the change is still needed, apply the patch to the new crate in a temporary directory using the procedure below. If it fails to apply, port the lazy generic-family lookup in `src/backend/fontconfig.rs` and `Collection::generic_families`, then regenerate the patch against the pristine crate.
3. The `[patch]` only applies when the version matches; `cargo tree -i fontique` should show the
   path source. A "patch was not used" warning means Slint moved to another fontique version.

The fontconfig FFI stays inside the vendored dependency. Haul's handwritten unsafe code is
scoped to the native macOS and Windows desktop modules. [Workspace lints](../Cargo.toml) · [Native crate lints](../crates/haul-native/Cargo.toml)

## i-slint-core 1.18.1 (`i-slint-core/`, `i-slint-core.patch`)

Unmodified i-slint-core 1.18.1 from crates.io (Slint's licences kept in `LICENSES/`; Haul uses
it under the Royalty-free option as part of the app, and this copy of the source stays under
Slint's licences), plus `i-slint-core.patch`, wired in through `[patch.crates-io]`.

**Why.** Slint's Linux tray (`items/system_tray/ksni.rs`) has ksni own the well-known name
`org.kde.StatusNotifierItem-<pid>-<n>`. Inside a Flatpak the app may only own names its
manifest lists, and the pid isn't fixed (2 when started on its own, 3 or more when `haul
<command>` or the browser's native host starts it), so the tray failed whenever Haul wasn't
pid 2; and Flathub's linter rejects owning those names at all. The patch passes
`disable_dbus_name(true)` when `/.flatpak-info` exists, so ksni registers the tray with the
watcher by the connection's unique name, as ksni's documentation advises for sandboxes. The
manifests no longer list `--own-name=org.kde.StatusNotifierItem-*`.

On macOS, `SlintContext::prepare_system_fonts` starts CoreText font discovery on a worker.
Haul calls it while preparing the GPU. The next context on the calling thread takes that scan
and waits for it on the first text operation. Each context still gets its own Slint font
collection, including system and user fonts. If the worker fails, the context discovers fonts
synchronously.

The main window uses `WindowInner::set_content_zoom` to scale its interface. Slint combines
this multiplier with the display scale for layout, drawing, accessibility and pointer input.
Moving between displays preserves the chosen zoom.

**Upgrading Slint.** Check upstream support for sandbox tray registration, macOS font
discovery and per-window content zoom. Remove each corresponding patch when upstream supplies
that behavior. Once all three are upstream, remove the vendored crate and its `[patch.crates-io]`
entry. To carry a remaining fix forward, apply the remaining hunks to the new upstream source.

## Reapply a vendored patch

Run from the repository root after downloading the upstream crate into Cargo's registry source
cache. Set `dep` and `dep_version` to the version you are checking. The current pairs are
`fontique` / `0.11.1` and `i-slint-core` / `1.18.1`.

```sh
dep=fontique
dep_version=0.11.1
stage=$(mktemp -d)
cp -R "${CARGO_HOME:-$HOME/.cargo}"/registry/src/index.crates.io-*/"$dep-$dep_version" "$stage/$dep"
patch -p1 -d "$stage/$dep" < "third_party/$dep.patch"
diff -qr -x .cargo-ok "$stage/$dep" "third_party/$dep"
```

For the pinned version the comparison should be empty. For an upgrade, review the differences
and update the vendored directory and patch together. Keep upstream license files and omit
Cargo's local `.cargo-ok` marker.
