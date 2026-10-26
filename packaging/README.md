# Arch Linux packaging

`PKGBUILD` builds ChairPhoto from a tagged GitHub release. It is kept in-tree so the
dependency list stays in step with the code; the AUR copy is a mirror of these files, not a
separate source of truth.

## Layout

| File | Purpose |
|---|---|
| `PKGBUILD` | The package recipe. |
| `chairphoto.desktop` | Launcher entry for the `chairphoto` binary, plus the `chairphoto://` scheme registration. |
| `icons/` | The app icon, installed into `hicolor` at each size `PKGBUILD` needs. |
| `omarchy/chairphoto.lua` | Hyprland window rule for Omarchy, keeping the app opaque (see below). |

## Third-party notices (`THIRD_PARTY_LICENSES.txt`)

`THIRD_PARTY_LICENSES.txt` (repository root) collects the license text for every crate in
`chairphoto-app`'s dependency graph as packaged — default features plus the `flickr`/`smugmug`
opt-ins `build()` enables below — deduplicated by exact text. `PKGBUILD` installs it under
`/usr/share/licenses/chairphoto/`, next to `LICENSE` and the other bundled notices
`MODULE_LICENSING.md` documents.

It is generated with [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) from two
repo-root files: `about.toml` (the accepted-license allowlist and scan settings) and
`about.hbs` (the plain-text Handlebars template). It is committed rather than generated inside
`build()`, so a `makepkg` build stays offline — the same reason `prepare()` runs `cargo fetch`
ahead of time rather than letting `build()` reach the network. Regenerate it after any change
to `Cargo.lock` (a dependency added, removed, or bumped to a version with different license
text):

```bash
cargo install --locked --features cli cargo-about@0.9.2   # once; a dev-only tool, not a build dependency
cargo about generate about.hbs -m crates/app/Cargo.toml --features flickr,smugmug \
  --locked --fail -o THIRD_PARTY_LICENSES.txt
git diff --stat THIRD_PARTY_LICENSES.txt   # review before committing
```

The version is pinned and must match `.github/workflows/ci.yml`'s "Third-party notices
staleness check" exactly: `cargo-about`'s own license-detection corpus and output formatting
can shift between releases even with an unchanged `about.toml`/`about.hbs`, which would make a
locally-regenerated file read as "stale" against a differently-pinned CI (or vice versa).
Bump both together, deliberately, when there's a reason to move to a newer `cargo-about`.

`-m crates/app/Cargo.toml` (without `--workspace`) scans the shipped binary's own graph:
`chairphoto-app` plus its path dependencies `chairphoto-core`/`chairphoto-model`, not every
workspace member's dev-dependencies. `--fail` makes `cargo-about` exit non-zero if any crate's
license doesn't resolve against `about.toml`'s `accepted` list, which is how a dependency
change that introduces a new license gets caught here instead of shipping unreviewed: add the
new SPDX id to `accepted` (with a comment, matching the ones already there) only after checking
it's compatible with linking into a GPL-3.0-only binary — permissive is fine, anything
copyleft needs the same reasoning `MODULE_LICENSING.md` gives for MPL-2.0, and anything else
needs a maintainer decision, not a reflexive allow. `about.toml`'s `targets` is pinned to
`x86_64-unknown-linux-gnu` (this package's only target) specifically so a dependency that is
real in the full cross-platform graph but never actually linked into this binary doesn't need
vetting at all — lifting that pin during the #244 investigation surfaced exactly one such case,
`libfuzzer-sys` under the unreviewed `NCSA` license, confirming the filter earns its keep.

CI regenerates the file on every push and fails if it differs from the committed copy
(`.github/workflows/ci.yml`, "Third-party notices staleness check"), so a `Cargo.lock` change
that should have come with a regenerated notices file can't merge silently out of date.

## Why `omarchy/chairphoto.lua` exists

Omarchy 4 tags every window `default-opacity` and applies `opacity = "0.985 0.96"` to the
tag, so the wallpaper shows faintly through every app. For a photo editor that is a defect:
every tone judged in Develop is mixed with whatever is behind the window. No Wayland
protocol lets an app ask the compositor to make it opaque, and the app should not run
`hyprctl` to change a user's compositor behind their back, so the fix is a window rule.
Omarchy keeps such rules per app under `default/hypr/apps/` (DaVinci Resolve and RetroArch
opt out for the same reason); `omarchy/chairphoto.lua` is that file, ready to submit
upstream. Until it lands there, users add the same line to their own `hyprland.lua` — the
top-level README shows it.

## Why `onnxruntime-cpu` is an *optional* dependency

Face tagging and Smart Tagging run inference through `ort`. Left alone, `ort` downloads its
own ONNX Runtime during the build — fine for development, wrong for a distro package, which
must build from declared dependencies rather than an unpinned network fetch.

`crates/core/Cargo.toml` turns `download-binaries` off and enables ort's `load-dynamic`
instead, so the binary carries no `libonnxruntime` in its `NEEDED` entries and `dlopen`s the
library on first use. That is what lets this recipe list it under `optdepends`: a user who
never opens face tagging or Smart Tagging does not install a ~25 MB inference runtime to run
a photo organiser. It matches how `exiftool`, `ffmpeg`, and ImageMagick are already treated —
missing one degrades its feature and nothing else.

The catch is that ort does not degrade politely. Its loader **hangs indefinitely with no
error** when the library is absent, which is worse than crashing: no message, no recovery,
and a wedged worker. So `crates/core/src/plugins/onnx.rs` loads the library itself first,
caches the verdict, and returns an error before anything reaches ort. It mirrors ort's own
resolution (`ORT_DYLIB_PATH`, then next to the executable, then the loader's search path) and
asks the same three questions ort asks — symbol present, version at or above the floor, and
`GetApi` non-null at that level — because a probe answering a different question would let
the hang through.

`check()` asserts the outcome rather than trusting it: if `libonnxruntime` ever reappears in
`NEEDED`, the `load-dynamic` feature was lost somewhere and this "optional" dependency
quietly became mandatory again, with nothing else in the build objecting.

That assertion only proves the runtime isn't hard-linked; a package can still pass it while
inference is wholly unwired, in either direction — the probe rejecting a good runtime, or a
missing one hanging instead of erroring. Nothing else in packaging said anything about that
until #43: `check()` also runs `plugins::onnx`'s and `plugins::smarttags::embed`'s own unit
tests, unconditionally proving a missing/unusable runtime is reported rather than hung on, and
(self-skipping, loudly, when the build host has no runtime to find — a clean chroot never
does, since onnxruntime-cpu is an optdepend) proving a present one is accepted and can actually
build and run a session.

### GPU

`onnxruntime-cuda` provides the same soname and conflicts with `onnxruntime-cpu`, so the two
are drop-in alternatives — the same binary runs against either. Whether the GPU is actually
used is decided at *build* time, though: the CUDA execution provider only exists in a build
with the `faces-cuda` / `smarttags-cuda` features, which this package does not enable.
Installing `onnxruntime-cuda` alongside this package therefore satisfies the runtime and
still runs on CPU. GPU inference needs a package variant built with those features.

## Why `options=(!lto)`

makepkg turns LTO on globally (`OPTIONS=(... lto)` with `LTOFLAGS="-flto=auto"`). Two
dependencies compile C or assembly through the `cc` crate — `libsqlite3-sys`, which builds
the bundled SQLite, and `ring` — so they pick up `-flto=auto` and emit bitcode. rustc then
links with `-fuse-ld=lld` and no `-flto`, so the LTO codegen step never runs and those
objects contribute no symbols:

```
ld.lld: error: undefined symbol: sqlite3_step
ld.lld: error: undefined symbol: ring_core_0_17_14__aes_nohw_encrypt
```

Pure-Rust dependencies link fine, which is why only these two appear. This failure only
shows up under `makepkg` — the flags come from `/etc/makepkg.conf`, not from the project, so
an ordinary `cargo build` never reproduces it.

## Signing, and switching to a verified source

The guidelines ask that sources be verified with PGP signatures wherever possible. The
`sha256sums` in `PKGBUILD` already prove *integrity* — that the tarball has not changed since
the hash was written — but not *authenticity*, that it came from this project at all. A signed
tag closes that, and also defends against a force-pushed tag silently changing what a release
points at.

The signing key exists and the repository is configured to sign tags:

```
F811994B5376B3AF01DD2896589E06E08AD289E9   ed25519, expires 2028-08-05
```

`git config --local tag.gpgsign true` is set, so `git tag` signs by default. Commit signing is
deliberately left off — it prompts for the passphrase on every commit and buys nothing here.

**This is not active yet.** `v2026.8.0` was tagged before the key existed, and a recipe that
demands a signed tag cannot build an unsigned one. Retagging it would be a force-push, which
the guidelines specifically warn against. So the switch below applies at the **next** release,
whose tag will be signed.

### The switch

Apply all of this together, never piecemeal — a signed source with an unsigned tag fails, and
a git source with the tarball's directory layout fails too.

```diff
 makedepends=(
   'cargo'
   'clang'
   'fontconfig'
   'freetype2'
+  'git'
   'pkgconf'
 )

+# git rev-parse "v$pkgver" — the *tag object* hash, not the commit it points at. Pinning the
+# object means a force-pushed tag changes the hash and fails the build instead of silently
+# altering what gets packaged.
+_tag=0000000000000000000000000000000000000000
+validpgpkeys=('F811994B5376B3AF01DD2896589E06E08AD289E9')
+
-source=("$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz"
+source=("$pkgname::git+$url.git?signed#tag=$_tag"
         "$pkgname.desktop")
-sha256sums=('9243bce8e428bf534228c598f0b5e78cb932684adf4fa91965d583bd1ebb2ebf'
+# SKIP is correct for a VCS source: integrity comes from the pinned tag object and its
+# signature, which `?signed` makes makepkg verify against validpgpkeys.
+sha256sums=('SKIP'
             'f886deeefb89b0ac96497bf02e6307539175fbb99a498ba3f40ed8ff14e10f00')
+
+# Guards against bumping pkgver without updating _tag: the version is derived from the tag
+# that was actually checked out.
+pkgver() {
+  cd "$pkgname"
+  git describe --tags | sed 's/^v//'
+}
```

Then replace every `cd "ChairPhoto-$pkgver"` with `cd "$pkgname"` — makepkg names a git
checkout after the `name::` prefix, not `<repo>-<version>` as with a tarball.

Naming the source `$pkgname::` keeps that directory stable across releases; without it the
clone is named after the repository (`ChairPhoto`), which is capitalised differently.

### Publishing the public key

Anyone verifying the tag needs the public key. Export it with:

```bash
gpg --export --armor F811994B5376B3AF01DD2896589E06E08AD289E9
```

Adding it to GitHub is optional and only affects the "Verified" badge on tags. The `gh` CLI
needs a scope the current token lacks:

```bash
gh auth refresh -s admin:gpg_key
gh gpg-key add <(gpg --export --armor F811994B5376B3AF01DD2896589E06E08AD289E9)
```

The key expires 2028-08-05. Extend it with `gpg --edit-key` before then, or signature
verification on new releases starts failing.

## Cutting a release

### Versioning

Calendar versioning: `YEAR.MONTH.RELEASE` — e.g. `2026.8.0`, then `2026.8.1` for the next
release that month, `2026.9.0` in September. `RELEASE` counts releases within the month and
restarts at `0`, so it is not a patch/minor distinction and carries no compatibility promise.

- **Never zero-pad the month.** `2026.08.0` is not valid semver ("invalid leading zero in
  minor version number") and Cargo refuses to build. Write `2026.8.0`.
- **One version source** (#167): `[workspace.package] version` in the root `Cargo.toml`. Every
  member crate (`chairphoto-core`, `chairphoto-model`, `chairphoto-app`) pulls it with
  `version.workspace = true` instead of carrying its own. `packaging/PKGBUILD`'s `pkgver`
  must match it — `prepare()` asserts this on every build — so bump both together; there is
  no other manifest to keep in step.
- Tag a release `vYEAR.MONTH.RELEASE`, matching `Cargo.toml` and `PKGBUILD` exactly. The last
  tagged release is `v2026.8.0`; `[workspace.package] version` and `pkgver` are already bumped
  together to `2026.10.0` for the next one — tagging `v2026.10.0` is what's left.

### Steps

1. Bump `[workspace.package] version` in the root `Cargo.toml` — the one version source
   (see "Versioning" above).
2. Tag and push. `-s` signs it; `tag.gpgsign` makes that the default, but being explicit
   documents the intent:
   ```bash
   git tag -s v2026.8.1 -m "ChairPhoto 2026.8.1"
   git verify-tag v2026.8.1        # confirm before pushing
   git push origin v2026.8.1
   ```
3. Create the GitHub release for that tag so the source tarball URL resolves.
4. Set `pkgver` in `PKGBUILD` to match — `prepare()` refuses to build if the two disagree —
   then refresh the checksums:
   ```bash
   cd packaging
   updpkgsums          # from pacman-contrib
   ```
   Every source needs a real hash. The one exception is a VCS source, where `SKIP` is correct
   because integrity comes from the pinned tag object instead — see the section above.
5. Build and install locally to verify:
   ```bash
   makepkg -si
   ```
6. Lint before publishing:
   ```bash
   namcap PKGBUILD
   namcap chairphoto-*.pkg.tar.zst
   ```
   `namcap PKGBUILD` is clean. On the package, these findings are expected (seen for
   2026.10.0, #269); anything else is new and needs a look:
   - **E: Uncommon license identifiers … Found 9/10 required license files.** namcap counts
     the files under `/usr/share/licenses/chairphoto/` against the uncommon identifiers in
     `license=()`; it does not read them. Every crate licence text (MIT, ISC, BSD, Zlib,
     Unicode-3.0, …) is shipped in full in the single `THIRD_PARTY_LICENSES.txt`, so nothing
     is missing.
   - **W: Unused shared library `/usr/lib64/ld-linux-x86-64.so.2`.** The dynamic loader of
     every dynamically linked program; namcap reports it routinely.
   - **W: Dependency included, but may not be needed (`vulkan-icd-loader`, `wayland`).**
     Both are loaded at runtime (dlopen), so namcap does not see them used; the app cannot
     open a window without them. Keep them in `depends=` — see the comment there.

   `makepkg` may also print `libfakeroot internal error: payload not recognized!` during
   `package()`. For 2026.10.0 the package was still created and installs; the message was
   not investigated further.

**The tag is created at step 2 — not before.** Step 1 (bump `Cargo.toml`) and the `pkgver`
half of step 4 can land in their own commit ahead of steps 2–3, to prepare this recipe for a
release that has not been cut yet (its tag does not exist, so its GitHub release tarball does
not either). In that gap, `sha256sums`' first entry is necessarily still the *previous*
release's hash — there is nothing real to hash for the new `pkgver` until step 2 creates the
tag and step 3 publishes the tarball it names. Leave it as a visible, known-wrong placeholder
(commented as such) rather than guessing; a plain `makepkg` correctly fails integrity on it
until step 4's `updpkgsums` replaces it with the real hash, which needs the tag and the
release to already exist.

## Testing without a release

To exercise the recipe against the working tree, build a tarball shaped like GitHub's and
point the recipe at it:

```bash
VER=$(sed -n 's/^version = "\(.*\)"/\1/p' ../Cargo.toml | head -n1)
git -C .. archive --format=tar.gz --prefix="ChairPhoto-$VER/" -o "/tmp/chairphoto-$VER.tar.gz" HEAD
cp "/tmp/chairphoto-$VER.tar.gz" .
makepkg -si --skipchecksums   # picks the local tarball over the release URL
```

Note this packages committed content only — `git archive` ignores uncommitted changes.

## Updating the package

`pkgrel` increments when the recipe changes but the source does not (a corrected dependency,
a fixed install path). It resets to `1` on every `pkgver` bump.
