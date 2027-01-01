# Scripts

Runtime/build tooling lives here. None of the desktop app or RustySubs requires
Python, Node.js or Tk at runtime; Python is only used by optional release
automation helpers on CI/maintainer machines.

| Script | Purpose |
|---|---|
| `build-release.ps1` | Safe Windows build wrapper for the `release` (default), `-Fast`, and `-Dev` profiles: refuses to overwrite a running executable (`-StopRunning` closes it gracefully), validates `STREMIO_UPDATE_PUBLIC_KEY` for release builds, prints profile/output path/elapsed time/size/SHA-256, and supports `-Check` (`cargo check`), `-NoLto` (release only, local smoke tests), `-Timings` (Cargo HTML timing report), and `-Offline`. |
| `soak-test.ps1` | Isolated data-dir process-tree soak test recording working set, private bytes, CPU, threads and handles as JSON Lines. |
| `verify-vendor-patches.ps1` | Verifies vendored Slint patch markers and notes are present, `vendor/stream-server` stays removed, and `Cargo.toml` keeps the pinned `m7kor/stream-server` revision. |
| `check-unsafe-safety.ps1` | Static check that `unsafe` blocks/calls have a nearby `// SAFETY:` comment and `unsafe fn`/`unsafe impl`/foreign blocks have `# Safety` docs. Default repo scan reports without failing; use `-Strict -Paths ...` to enforce a clean scope (see `FFI_SAFETY.md`). |
| `pack_installer.ps1`, `stage_windows_msvc_runtime.ps1` | Windows installer payload and MSVC runtime staging used by `setup/create_setup.cmd` and release CI. |
| `generate_theme_catalog.py` | Regenerates `app/src/theme_presets.rs` and generated theme blocks from `app/assets/themes/selene-palettes.json` (Python 3, standard library only). |
| `generate_release_notes.py` | Builds Markdown release notes from `CHANGELOG.md`, git history and release assets (Python 3, standard library only). |
| `generate_sbom.py` | Produces deterministic CycloneDX 1.5 SBOM from `Cargo.lock` (Python 3, standard library only). |

## Notes

- Use the `dev` profile for normal UI iteration (`./scripts/build-release.ps1 -Dev`
  or `cargo build -p rusty-stremio --bin rusty-stremio`): incremental, keeps
  `line-tables-only` crash info, dependencies have no debug symbols. Use
  `-Check` for fast compile-only validation.
- Use `-Fast` (`target/fast`) for optimized local runtime testing and
  `-NoLto -Timings` only for local release smoke tests. `release` (ThinLTO,
  stripped) is for shipping/sign-off; `-StopRunning -Offline` is the
  reproducible local release command.
- Profiles have separate target directories (`target/debug`, `target/fast`,
  `target/release`); avoid switching profiles mid-session because changing
  profiles rebuilds dependencies. The first build per profile is the slow one.
- Crash line tables come from the `dev`/`debugging` profiles. `fast` builds
  omit debug info, and release builds are stripped by design.
- Keep the signed-release key workflow in `.github/workflows/release.yml` as
  the source of truth; never commit private keys into the repository.
- Vendor updates must be followed by `scripts/verify-vendor-patches.ps1` and the
  notes in `vendor/i-slint-core/PATCHES.md`. `stream-server` is no longer
  vendored; it is pinned as a Git dependency from `m7kor/stream-server` in the
  workspace `Cargo.toml`.
