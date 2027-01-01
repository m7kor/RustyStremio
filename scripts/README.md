# Scripts

Runtime/build tooling lives here. None of the desktop app or RustySubs requires
Python, Node.js or Tk at runtime; Python is only used by optional release
automation helpers on CI/maintainer machines.

| Script | Purpose |
|---|---|
| `build-release.ps1` | Safe Windows release/fast build wrapper: refuses to overwrite a running executable (`-StopRunning` closes it gracefully), validates `STREMIO_UPDATE_PUBLIC_KEY` when set, prints elapsed time, size and SHA-256. |
| `soak-test.ps1` | Isolated data-dir process-tree soak test recording working set, private bytes, CPU, threads and handles as JSON Lines. |
| `verify-vendor-patches.ps1` | Verifies vendored Slint patch markers and notes are present, `vendor/stream-server` stays removed, and `Cargo.toml` keeps the pinned `m7kor/stream-server` revision. |
| `pack_installer.ps1`, `stage_windows_msvc_runtime.ps1` | Windows installer payload and MSVC runtime staging used by `setup/create_setup.cmd` and release CI. |
| `generate_theme_catalog.py` | Regenerates `app/src/theme_presets.rs` and generated theme blocks from `app/assets/themes/selene-palettes.json` (Python 3, standard library only). |
| `generate_release_notes.py` | Builds Markdown release notes from `CHANGELOG.md`, git history and release assets (Python 3, standard library only). |
| `generate_sbom.py` | Produces deterministic CycloneDX 1.5 SBOM from `Cargo.lock` (Python 3, standard library only). |

## Notes

- Prefer `scripts/build-release.ps1 -Offline` for local reproducible builds.
- Keep the signed-release key workflow in `.github/workflows/release.yml` as
  the source of truth; never commit private keys into the repository.
- Vendor updates must be followed by `scripts/verify-vendor-patches.ps1` and the
  notes in `vendor/i-slint-core/PATCHES.md`. `stream-server` is no longer
  vendored; it is pinned as a Git dependency from `m7kor/stream-server` in the
  workspace `Cargo.toml`.
