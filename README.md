<p align="center">
  <img src="app/assets/rustystremio-icon.png" alt="RustyStremio icon" width="96" />
</p>

<h1 align="center">RustyStremio</h1>

<p align="center">
  <strong>A fast, lightweight, native desktop client for Stremio — built from scratch in Rust and Slint.</strong>
</p>

<p align="center">
  <a href="https://github.com/m7kor/RustyStremio/actions/workflows/release.yml"><img src="https://github.com/m7kor/RustyStremio/actions/workflows/release.yml/badge.svg" alt="Desktop release builds" /></a>
  <a href="https://github.com/m7kor/RustyStremio/actions/workflows/clippy.yml"><img src="https://github.com/m7kor/RustyStremio/actions/workflows/clippy.yml/badge.svg" alt="Clippy" /></a>
  <a href="https://github.com/m7kor/RustyStremio/releases"><img src="https://img.shields.io/github/v/release/m7kor/RustyStremio?color=7c3aed&label=release" alt="Latest release" /></a>
  <img src="https://img.shields.io/badge/Rust-2024_stable-orange.svg?logo=rust" alt="Rust 2024" />
  <img src="https://img.shields.io/badge/UI-Slint_1.17-blue.svg?logo=slint" alt="Slint UI" />
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey" alt="Windows and Linux" />
  <a href="LICENSE"><img src="https://img.shields.io/github/license/m7kor/RustyStremio?color=informational" alt="GPL-3.0 license" /></a>
</p>

<p align="center">
  <a href="https://github.com/m7kor/RustyStremio/releases">Releases</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="AUDIT_REPORT_AR.md">Project review & audit report (Arabic)</a>
</p>

---

## Overview

RustyStremio replaces the Electron/WebView shell and the separate Node.js streaming server with a single native Rust process. The UI is rendered with Slint/Skia, video playback uses `libmpv`, and the streaming server runs in-process.

The project is designed around four principles:

- **Native-first** — one desktop binary, native OS controls, and no Python/Node/Tk runtime for RustySubs or any core feature.
- **Local and private** — local SQLite storage, no telemetry, OS credential vaults for secrets, and scoped HTTP access controls.
- **Resource-conscious** — bounded caches, coalesced UI/event updates, pause-aware background work, and no idle polling loops.
- **Playback-only torrents** — RustyStremio never seeds: completed and idle torrents pause immediately, inactive engines are unloaded after 90 seconds, and no seeding controls are exposed.
- **Reliable by default** — signed updater manifests, transactional database migrations, backup/restore integrity checks, and explicit failure states instead of silent retries.

![RustyStremio interface](app/assets/rustystremio-preview.png)

---

## نظرة سريعة (العربية)

**RustyStremio** هو عميل سطح مكتب خفيف وسريع لـ Stremio، مكتوب بالكامل بلغة **Rust** وواجهة **Slint** الأصلية، مع خادم البث المدمج داخل نفس العملية دون الحاجة إلى Node.js أو Electron.

أبرز المزايا:

- **مشغّل فيديو أصلي** عبر `libmpv` مع دعم فك الترميز بالعتاد واختيار الترجمة والصوت.
- **RustySubs** للترجمات العربية: بحث وتنزيل من SubDL مع تخزين المفتاح في خزنة نظام التشغيل، مكتبة محلية مفهرسة، ومعاينة حية لنص الترجمة الفعلي أثناء التشغيل.
- **تخصيص كامل للترجمة**: الخط، الألوان، الحدود، الظل، الخلفية، الحجم والموضع، مع زر **Restore original** لاستعادة الأصل.
- **مكتبة محلية وسيرفر بث مدمج** مع إدارة تنزيلات، ترتيب ذكي للبثوث، ودعم Debrid.
- **واجهة عربية RTL** وثيمات متعددة، أفاتار للملفات، لوحة أوامر `Ctrl+K`، ودعم يد التحكم.
- **خصوصية وأمان**: قاعدة بيانات محلية، أسرار في خزنة النظام، نسخ احتياطي مشفّر اختياري، وتحديثات موقّعة.
- **بياناتك القديمة متوافقة**: يتم ترحيل بيانات `stremio-native` تلقائيًا إلى مجلد `RustyStremio` مع الحفاظ على مفاتيح الخزنة وقاعدة البيانات.

---

## Why RustyStremio?

| | Official desktop stack | RustyStremio |
|---|---|---|
| Runtime | Electron/WebView + Node.js server | One native Rust process |
| Processes | ~10 | **1** |
| Idle RAM (measured v1.0.0) | 814.4 MB | **358.6 MB** |
| Idle CPU (measured v1.0.0) | — | **~0.19%** |
| Threads | 190 | **72** |
| Handles | 4,872 | **891** |

> These figures are observational measurements from a settled Windows x64 idle session, not a controlled laboratory benchmark. See the performance section in [CHANGELOG.md](CHANGELOG.md) for context.

---

## Features

### Playback

- **Native `libmpv` playback** with hardware decoding for H.264, HEVC, AV1 and VP9.
- **Primary and secondary subtitles**, forced subtitle handling, subtitle delay, size/position, and drag-and-drop or file-picker loading.
- **Subtitle appearance studio** — font, text/outline/background colors, outline width, shadow, background opacity, size, vertical position, and ASS override; changes apply live and persist per profile.
- **Live subtitle preview** — the RustySubs panel shows the current movie/episode and mirrors the actual on-screen subtitle line from mpv, including external, embedded and remote tracks, with subtitle delay already applied.
- **RustySubs** — automatic Arabic subtitle provisioning:
  - read-only local library for `.srt`, `.ass`, `.ssa`, `.vtt` files and ZIP packs;
  - ranked local matching before any network request;
  - verified SubDL search/download fallback with the API key stored only in the OS credential vault;
  - voice-sync alignment using a short ffmpeg audio window around the current playback position;
  - optional organized saving under `Shows/` or `Movies/` without overwriting existing files;
  - content-addressed cache, resolution cache, single-flight provisioning, failure backoff, and per-profile library indexes;
  - manual fetch with **F4** (rebindable) or the subtitle-menu button, bypassing failure backoff for the current playback.
- **Playback-only torrents** — no seeding; completed/idle torrents pause promptly and inactive engines are removed after 90 seconds.
- **Player fullscreen shortcut** — double left-click (or double right-click) on the video toggles fullscreen; single click toggles play/pause and right-click opens the context menu.
- **Playback tools** — A/B loop, episode-aware sleep timer, anime/recap/credits/preview skip with TheIntroDB, AniSkip, embedded chapters and silence fallback, HDR modes, screenshots, and timeline thumbnail previews.
- **Audio modes** — stereo, spatial/Omniphony modes with binaural HRTF, room/reflection/reverb controls, and 7.1 virtual surround where supported.
- **Anime4K and AMD FSR** shader presets exposed through the Rust UI and loaded into mpv.

### Browsing and library

- **Stremio Core** integration for catalogs, search, library, add-ons, calendar, and stream resolution.
- **Resilient add-ons and metadata** — transient add-on request retries, stale-if-error HTTP cache fallback when a provider is temporarily unreachable, detailed failing-add-on errors, and external subtitle bursts capped at 16 prioritized tracks to avoid rate limits.
- **Add-on update center** — background update detection against each installed manifest URL, per-card update badges and one-click **Update** buttons, **Check updates**, **Update all (N)** and a persistent **Auto-update** toggle that upgrades add-ons in place through Stremio Core and syncs them to the signed-in account.
- **Discover, Movies, Shows, Anime and Kids** tabs with catalog filters and paging.
- **Details pages** with poster/backdrop artwork, metadata, ratings, cast, episodes, stream filters, debrid availability and quick quality filters.
- **Native Download Manager** — profile-scoped HTTP downloads with strict `Content-Range` validation, safe Range resume and automatic full-restart fallback when a server ignores Range, `.part` recovery with fsync + atomic completion, pause/cancel, and bandwidth limits.
- **Local media library** — incremental folder scanning, filename parsing, media fingerprinting, sidecar subtitle discovery, and direct playback. File-system changes are debounced and only scan what changed.
- **Hover trailer previews** using a dedicated secondary mpv worker with generation cancellation.

### Desktop experience

- **Themes and Theme Studio** — 37 built-in/Selene color presets, wallpapers, semantic token editing, gradients, UI scale, border radius and glow controls.
- **Profiles** — local profiles, avatars, full-bleed “Who’s Watching” chooser, and live profile switching.
- **Direct-to-Home launch** — no startup splash or launcher chooser: the active profile resumes directly onto the Home board; the chooser stays available from the profile menu and as a fallback for damaged profiles.
- **Localization** — English, Arabic (full RTL) and Portuguese.
- **Command palette** — `Ctrl + K` fuzzy launcher for pages, library items, profile switching, actions, themes and search.
- **Keyboard and gamepad** — remappable hotkeys with conflict detection, XInput/Windows.Gaming.Input controller support, and fullscreen handling across window/state changes.
- **System integration** — Windows taskbar media controls, SMTC/MPRIS media session, themed system tray, Discord Rich Presence (optional), keep-awake during playback, `stremio://` and `magnet:` handling.
- **Reliability & diagnostics** — **Reliability Monitor** (bounded 30-second process telemetry with memory-growth and unclean-shutdown detection), **Stream Doctor** (streaming server, cache, disk, add-ons, downloads and stability checks), **Performance Lab** (per-version startup/session/benchmark/speed-test baselines), and a **Network Speed Test** that measures latency and throughput and can automatically apply an 80% download cap, all under **Backup & Diagnostics** and included in redacted diagnostic archives.
- **Safe backups and updates** — streaming backup creation/restore through a temporary validated database with atomic swap and live-settings preservation; Ed25519-signed installer verification with end-to-end tamper/key tests; `scripts/soak-test.ps1` for process-tree memory/CPU/handle soak measurements.

---

## Download

All downloads live on the [RustyStremio releases page](https://github.com/m7kor/RustyStremio/releases). The current published version is **v1.2.1**:

| Platform | Format | Asset |
|---|---|---|
| Windows | Installer | [RustyStremioSetup-v1.2.1-x64.exe](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/RustyStremioSetup-v1.2.1-x64.exe) |
| Windows | Updater ZIP | [rusty-stremio-v1.2.1-x86_64-pc-windows-msvc.zip](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio-v1.2.1-x86_64-pc-windows-msvc.zip) |
| Windows | Portable ZIP | [rusty-stremio-v1.2.1-windows-x64-portable.zip](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio-v1.2.1-windows-x64-portable.zip) |
| Arch Linux | Pacman package | [rusty-stremio-1.2.1-1-x86_64.pkg.tar.zst](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio-1.2.1-1-x86_64.pkg.tar.zst) |
| Debian / Ubuntu | `.deb` | [rusty-stremio_1.2.1-1_amd64.deb](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio_1.2.1-1_amd64.deb) |
| Fedora / RHEL | `.rpm` | [rusty-stremio-1.2.1-1.x86_64.rpm](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio-1.2.1-1.x86_64.rpm) |
| Linux | Standalone binary | [rusty-stremio-v1.2.1-x86_64-unknown-linux-gnu](https://github.com/m7kor/RustyStremio/releases/download/v1.2.1/rusty-stremio-v1.2.1-x86_64-unknown-linux-gnu) |

The Windows installer provides a native dark setup flow, optional cleanup of previous app data, desktop/Start Menu shortcuts, `stremio://` protocol registration, silent update installation, and a standard uninstaller. The portable ZIP keeps its data in a `data/` folder beside the executable.

> **Development build notice:** `main` is a ground-up native rewrite. Some edge cases may differ from the official Stremio client. Please report reproducible bugs through [GitHub Issues](https://github.com/m7kor/RustyStremio/issues).

### Hardware requirements

- **Windows x64:** x86-64-v3 baseline (AVX2/BMI2) for published binaries, OpenGL 3.3+ for Skia UI rendering and shaders, and GPU decoding support for the desired codecs.
- **Linux:** x86_64 with OpenGL 3.3+, `libmpv`, and the packaged/Flatpak runtime dependencies.

---

## RustySubs in Detail

RustySubs is a native Rust subsystem (`app/src/rustysubs/`) with no external runtime:

1. **Resolution cache** — media fingerprints (title, aliases, year, season/episode, release source/group, duration/FPS bucket) map to a content-addressed subtitle store. Local resolutions expire after 24 hours and remote resolutions after 7 days, with bounded entries and periodic content garbage collection.
2. **Single-flight provisioning** — duplicate playback events for the same media cannot launch overlapping searches or downloads.
3. **Failure backoff** — key rejection and rate limits are suppressed for 10 minutes, offline failures for 45 seconds, and no-match results for 3 minutes per profile/media. Failures clear on reconnect or successful resolution.
4. **Per-profile local index** — subtitle folders are scanned incrementally (unchanged files and archives are reused), limited by depth/count/size, and isolated per profile so one profile cannot garbage-collect another profile’s extracted archive entries.
5. **Safety limits** — subtitle/archive size caps, archive member limits, path traversal protection, no-overwrite saves, and bounded UTF-8/Windows-1256 decoding.
6. **Live preview** — the preview uses mpv’s observed `sub-text` property for the exact line currently displayed, with a file-parsed fallback when no subtitle line is active. Changing appearance controls updates the preview immediately.
7. **Voice sync** — extracts a bounded 16 kHz mono audio window with ffmpeg and correlates speech activity against subtitle cue positions; paused playback never starts analysis, and the 3-minute recheck is configurable.
8. **Manual fetch (F4)** — pressing `F4` (rebindable in Shortcuts) fetches/loads the best local or SubDL Arabic subtitle for the current video immediately, bypassing recent-failure backoff and the auto-download preference; the subtitle menu exposes the same action.

The SubDL API key is validated before storage and held only in the OS credential vault under `provider/<profile>/subdl`. It is never written to settings, logs, diagnostics or backup metadata.

---

## Data, Storage and Privacy

RustyStremio stores data in `%LOCALAPPDATA%\RustyStremio` on Windows and the platform data directory on Linux/macOS:

| Path | Purpose |
|---|---|
| `stremio.db` | Profiles, settings, library state, HTTP cache, downloads and local media index |
| `logs/` | Rotating application logs |
| `logs/reliability/` | Bounded Reliability Monitor session journal and clean-shutdown marker |
| `performance/lab.jsonl` | Performance Lab per-version startup/session/benchmark history (bounded, local only) |
| `diagnostics/stream-doctor.json` | Latest Stream Doctor report |
| `cache/image-cache-v1/` | Bounded poster/artwork disk cache |
| `cache/streaming-server/` | Torrent/streaming cache managed by the embedded server (playback only, never seeds) |
| `cache/rustysubs/` | Subtitle content store, resolution index and per-profile library caches |
| `streaming-server/` | Stream-server settings and tools |
| `downloads/` | Native Download Manager destinations |
| `plugins/` | Optional Lua plugins |
| `updates/` | Staged auto-update installers |
| `backups/` | User-created backup archives |

Key behavior:

- **Automatic migration:** first launch moves `%LOCALAPPDATA%\stremio-native` to `%LOCALAPPDATA%\RustyStremio` atomically where possible, or uses a staged copy fallback, and rewrites absolute paths in migrated settings.
- **Portable mode:** create a `portable.flag` file beside `RustyStremio.exe`; all data is kept in `data/` beside the executable and background self-update installation is disabled.
- **Data directory override:** `RUSTYSTREMIO_DATA_DIR` (or legacy `STREMIO_DATA_DIR`) redirects all data for testing or advanced setups.
- **Credential vault:** Stremio session tokens, SubDL keys, debrid keys, integration tokens and download source headers live in Windows Credential Manager / macOS Keychain / Linux Secret Service. The legacy `stremio-native` service name is retained for compatibility. On startup, legacy plaintext token rows are migrated to the vault.
- **Permissions:** Unix data roots use owner-only permissions (`0700` directories, `0600` sensitive files); Windows applies a protected current-user/SYSTEM DACL, including portable and redirected roots.
- **Backups:** backups exclude secrets by default. Including secrets requires a passphrase of at least 12 characters and encrypts the secrets block with XChaCha20-Poly1305 using an Argon2id-derived key. Restore validates checksums and rejects unmanaged download destinations.
- **Diagnostics:** credential-bearing headers, query parameters and key/value tokens are redacted before diagnostics are archived.
- **No telemetry or analytics pipeline:** the Stremio Core `analytics` Cargo feature is disabled at build time, so its collection/upload module is not compiled in; the desktop environment's analytics hooks are no-ops. Catalog/image/update network requests go only to the endpoints required by configured add-ons, metadata providers, image hosts, GitHub release checks and the optional services you explicitly enable.
- **Streaming-server auth is fail-closed:** the desktop app uses a fresh 256-bit loopback token per run, while standalone server invocations generate and persist a 256-bit `auth-token` (owner-only on Unix) and require `X-Stremio-Token` for protected routes.
- **Signed updates:** tagged release builds fail early in CI if the Ed25519 signing secret/public key are missing or mismatched; release binaries refuse unsigned update manifests.

See [SECURITY.md](SECURITY.md) for the full security model and private vulnerability reporting process.

---

## Building From Source

### Prerequisites

**Windows**
- Rust toolchain (`msvc`) matching `rust-toolchain.toml`
- Visual Studio 2022 C++ Build Tools with the x64 MSVC v143 toolset and Windows SDK
- LLVM/Clang (libclang) for native bindings
- vcpkg for static libtorrent dependencies (release builds use the dynamic MSVC CRT `/MD` while vcpkg libraries remain static)

**Linux**
- Rust (`rust-toolchain.toml`), `pkg-config`, `libmpv-dev`, `libssl-dev`, `libfontconfig1-dev`, `libfreetype6-dev`, `libxkbcommon-dev`, Wayland/X11 headers, GTK 3 and appindicator development packages
- `ffmpeg` on `PATH` (or in the streaming-server tools directory) for voice sync and diagnostics

### Install vcpkg dependencies (Windows)

```powershell
& "$env:VCPKG_ROOT\vcpkg.exe" install `
  --x-manifest-root="$PWD" `
  --x-install-root="$PWD\vcpkg_installed" `
  --triplet=x64-windows-v3-static-md-release `
  --overlay-triplets="$PWD\triplets" `
  --overlay-ports="$PWD\vcpkg-overlays"
```

Do not substitute `x64-windows-static`: that triplet uses `/MT` and is incompatible with Skia’s `/MD` build.

### Build profiles and local workflow

Each Cargo profile has its own target directory (`target/debug`, `target/fast`,
`target/release`, `target/debugging`). Keep one profile for a work session:
switching profiles rebuilds the dependency graph from scratch. A cold full
build is dominated by the dependency tree (Skia, libtorrent, Turso, Stremio
Core) and the Slint compiler, and currently takes roughly 30-40 minutes on
Windows; incremental rebuilds of the app crate reuse the cached dependencies.

| Profile | Command | Output | Use |
|---|---|---|---|
| `dev` (default) | `cargo build -p rusty-stremio --bin rusty-stremio` | `target/debug/rusty-stremio.exe` | Normal UI/code iteration. Incremental, workspace `line-tables-only` debug info for crash line tables, dependencies built without debug symbols. |
| `check` | `cargo check -p rusty-stremio --bin rusty-stremio` | — | Quick type/borrow check without codegen or linking. |
| `fast` | `cargo build --profile fast -p rusty-stremio --bin rusty-stremio` | `target/fast/rusty-stremio.exe` | Optimized local test (opt-level 1, no ThinLTO, incremental). First build is cold; no debug info. |
| `release` | `cargo build --release -p rusty-stremio --bin rusty-stremio` | `target/release/rusty-stremio.exe` | Shipping/sign-off only. ThinLTO, opt-level 3, stripped (~180 MB because Skia/libtorrent/ICU are static). |
| `debugging` | `cargo build --profile debugging -p rusty-stremio --bin rusty-stremio` | `target/debugging/rusty-stremio.exe` | Rare full source-level debugging session with full dependency symbols (large/slow). |

```bash
git clone https://github.com/m7kor/RustyStremio.git
cd RustyStremio

# UI/code iteration loop: dev profile, incremental, keeps crash line tables
cargo build -p rusty-stremio --bin rusty-stremio

# Fast compile-only feedback (run this before full builds while editing)
cargo check -p rusty-stremio --bin rusty-stremio

# Optimized local build when runtime speed matters
cargo build --profile fast -p rusty-stremio --bin rusty-stremio

# Fully optimized release build (slow; do not use while iterating on UI)
cargo build --release -p rusty-stremio --bin rusty-stremio
```

On Windows, `scripts/build-release.ps1` wraps these profiles with a running-exe
guard, release signing-key validation, size/SHA-256 output, and build timing:

```powershell
./scripts/build-release.ps1 -Dev             # target/debug/rusty-stremio.exe
./scripts/build-release.ps1 -Fast            # target/fast/rusty-stremio.exe
./scripts/build-release.ps1 -Check           # cargo check, dev profile
./scripts/build-release.ps1 -StopRunning -Offline  # release -> target/release
./scripts/build-release.ps1 -NoLto -Timings  # local release smoke test + HTML timing report
```

Avoid `--release` while iterating on UI: ThinLTO plus the static native
libraries is the main 30-40 minute cost. `-NoLto` disables ThinLTO for a local
release test only; do not distribute that binary. The dev/debugging profiles
keep line tables (and PDBs via `split-debuginfo = "unpacked"`) for crash
symbolication; release binaries are intentionally stripped. `fast` builds have
no debug info by design, so reproduce crashes on a `dev` build when you need
line tables.

The desktop binary target is `rusty-stremio`; the product name is **RustyStremio**.

### Windows installer and portable ZIP

```powershell
setup\create_setup.cmd
```

The script builds the Rust + Slint installer in `installer/`, packages the portable archive, runs `scripts/stage_windows_msvc_runtime.ps1` to place the matching x64 `Microsoft.VC143.CRT` DLLs beside the app, validates runtime imports with `dumpbin`, and writes a SHA-256 manifest. Set `SKIP_BUILD=1` to repackage already-built release binaries.

### Tests and checks

```bash
cargo check --offline -p rusty-stremio --bin rusty-stremio
cargo test --offline -p rusty-stremio --bin rusty-stremio
cargo test --offline -p playback-mpv --lib
cargo clippy --offline -p rusty-stremio --all-targets -- -D warnings
```

The Rust workspace also includes tests for `core-env`, `credential-store`, `debrid`, `media-integrations`, `server-connector`, `stream-ranking`, and the pinned upstream `m7kor/stream-server` crate (no local vendor copy).

### Soak and performance measurements

- `scripts/soak-test.ps1` launches a build in an isolated data directory and samples the whole process tree (main app and helpers) every 10 seconds by default, recording working set, private bytes, CPU deltas, threads and handles to JSON Lines for long MPV sessions or the RustySubs open/close loop.
- In-app diagnostics live under **Settings > Backup & Diagnostics**:
  - **Reliability Monitor** runs automatically, keeping a bounded 30-second journal under `logs/reliability/` and flagging sustained memory growth or unclean shutdowns.
  - **Performance Lab** stores per-version startup/session baselines and deterministic BLAKE3/JSON/copy benchmarks in `performance/lab.jsonl`, flagging regressions.
  - **Stream Doctor** checks the embedded server, cache budget, disk space, add-ons, download queue and runtime stability and saves a report in `diagnostics/stream-doctor.json`.
  - All three summaries are embedded in redacted diagnostic ZIPs.

- Wiring and package documentation: [`FFI_SAFETY.md`](FFI_SAFETY.md)
- Dependency policy: [`deny.toml`](deny.toml)
- CI: `.github/workflows/` (`clippy.yml`, `release.yml`, `security-audit.yml`, `mpv-runtime.yml`)

---

## Architecture at a Glance

```
app/                    Slint UI + desktop application logic
  src/main.rs           Startup, services, event loop wiring
  src/mpv_*             libmpv session, playback sync, subtitles and UI projection
  src/rustysubs/        Native RustySubs subsystem (cache, pipeline, library, SubDL, sync, preview)
  src/models/           Core model projections for board/details/library/settings
  src/downloads.rs      Native HTTP download manager (strict Range validation, safe resume/fallback, fsync + atomic rename)
  src/reliability.rs    Reliability Monitor (bounded process telemetry + growth/unclean-shutdown detection)
  src/performance_lab.rs Per-version baselines, deterministic benchmarks and regression alerts
  src/stream_doctor.rs  On-demand streaming/cache/disk/add-on/download diagnostics
  src/local_library.rs  Local media scanner and watcher
  ui/                   Slint pages, components, theme and localization
playback-mpv/           Safe-ish FFI wrapper and actor around libmpv
core-env/               Desktop environment, storage and HTTP cache adapter for stremio-core
credential-store/       OS credential vault abstraction
debrid/                 Debrid provider clients
stream-ranking/         Deterministic offline stream ranking
server-connector/       Client for the embedded/standalone streaming server
stream-server crate   Pinned Git dependency to m7kor/stream-server (Axum + libtorrent, embedded; no vendor copy)
installer/              Native Rust + Slint Windows installer
flatpak/                Flatpak packaging metadata
scripts/                Release, SBOM, notes and packaging helpers
```

### Resource and reliability engineering

- Playback state updates are coalesced in the mpv actor (~10 Hz for timing properties) and the UI projection is scheduled on the Slint event loop with generation cancellation.
- Media metadata projection is throttled independently from high-frequency playback timing updates.
- Image downloads use SSRF-protected DNS resolution, content-type checks, response-size caps, retry backoff and bounded memory/disk caches with LRU/TTL maintenance.
- Catalog HTTP caching uses a bounded SQLite cache with single-flight misses, ETag/Last-Modified revalidation and stale entry cleanup.
- RustySubs scans skip unchanged local files/archives, cancelled downloads stop between candidate requests, and expired caches are pruned periodically rather than only once per process.
- The gamepad loop sleeps on a notification while disabled; the updater throttles automatic checks to once per day; the updater and all helper process launches use hidden windows on Windows.
- Pause-aware background tasks avoid running subtitle sync/voice analysis while playback is paused.
- Torrents never seed: completed/idle torrents pause promptly and inactive engines are removed after 90 seconds.
- Reliability Monitor (`logs/reliability/`), Performance Lab (`performance/lab.jsonl`) and Stream Doctor (`diagnostics/stream-doctor.json`) keep bounded, local-only history so regressions are detected per version without telemetry.

---

## CI, Releases and Signing

- `v*` tags trigger Windows and Linux release builds, producing the installer, updater ZIP, portable ZIP, Linux packages, SHA-256 checksums, release notes and an SBOM.
- Windows automatic updates verify the release’s `SHA256SUMS.txt` against its Ed25519 signature (`SHA256SUMS.txt.sig`) when `STREMIO_UPDATE_PUBLIC_KEY` is configured at build time; release builds refuse unsigned update manifests.
- Vulnerability scanning runs through `cargo-audit` and `cargo-deny`.
- The repository was renamed to **RustyStremio**; existing GitHub links and release assets continue through GitHub’s repository redirects and this README points at the canonical repository: <https://github.com/m7kor/RustyStremio>.

---

## Source Projects and Upstream Credits

RustyStremio is built from scratch in Rust and Slint, but its architecture and feature set are informed by the following projects and services. We are grateful to their authors and maintainers.

### Foundations and project lineage

| Project | What we use or learned from it |
|---|---|
| [Stremio Core](https://github.com/Stremio/stremio-core) and the pinned [perpetus fork](https://github.com/perpetus/stremio-core) | Core models, runtime, Addon/Stream/Library state, deep links and playback state machine; pinned at revision `4562b37` |
| [Stremio Web](https://github.com/Stremio/stremio-web) | Interaction model, UI structure, subtitle/player behavior and protocol compatibility reference |
| [Stremio Native](https://github.com/perpetus/stremio-native) (`stremio-native/stremio-native`) | Original native client foundation and lineage before the RustyStremio rebirth; legacy data and credential compatibility are preserved |
| [stream-server](https://github.com/perpetus/stream-server) / [m7kor stream-server fork](https://github.com/m7kor/stream-server) | Open-source replacement for Stremio’s `server.js`; embedded from the pinned `m7kor/stream-server` Git dependency |
| [MySubs Desktop](https://github.com/M7mdasi/MySubs-Releases) | Workflow inspiration for RustySubs: Arabic SubDL search, local library ranking, subtitle quality assessment, ZIP handling and organized saving — reimplemented natively in Rust |
| Hydra launcher-style installer | Visual and UX inspiration for the native Rust + Slint Windows installer (`installer/`) |

### Media, playback and visual technology

| Project | What we use or learned from it |
|---|---|
| [mpv / libmpv](https://github.com/mpv-player/mpv) | Playback, subtitle rendering, audio/video decoding, shaders, screenshots and timeline preview workers |
| [FFmpeg](https://ffmpeg.org) | Subtitle extraction, audio sampling for voice sync, probing, transcoding and helper pipelines |
| [Omniphony / liborender](https://github.com/mgth/Omniphony) | Spatial-audio decoder, binaural renderer, HRTF/SOFA support and OSC head-tracking controls (via the pinned mpv patch and runtime detection) |
| [Anime4K](https://github.com/bloc97/Anime4K) | Anime upscaling/restoration shader presets |
| [AMD FidelityFX Super Resolution (FSR)](https://github.com/GPUOpen-Effects/FidelityFX-FSR) | Spatial upscaling shader preset |
| [ThumbFast](https://github.com/po5/thumbfast) (MPL-2.0) | Persistent-worker, coalesced fast-seek and delayed exact-seek design for timeline previews; see [`licenses/thumbfast/NOTICE.md`](licenses/thumbfast/NOTICE.md) |
| [libtorrent](https://github.com/arvidn/libtorrent) and [librqbit](https://github.com/ikatson/rqbit) | BitTorrent session/streaming engines used by the embedded stream server |
| [shinchiro/mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake) | Pinned Windows libmpv runtime build workflow and patch pipeline |

### Interface, themes and assets

| Project | What we use or learned from it |
|---|---|
| [Slint](https://github.com/slint-ui/slint) | Native UI language, renderer integration and `winit` backend; local performance patches live in `vendor/i-slint-core` and `vendor/i-slint-renderer-skia` |
| [Skia](https://skia.org) | GPU-accelerated rendering backend through Slint |
| [Selene](https://github.com/mattxslv/Selene) (MIT) | Theme palettes, wallpapers and curated profile avatars; see [`licenses/selene/NOTICE.md`](licenses/selene/NOTICE.md) and [`licenses/selene/THIRD-PARTY-NOTICES.md`](licenses/selene/THIRD-PARTY-NOTICES.md) |
| [Playnite](https://github.com/JosefNemec/Playnite) (MIT) | Fullscreen theme template lineage referenced by Selene’s palette/theme catalog |
| [Omarchy](https://github.com/basecamp/omarchy) (MIT) | Theme/wallpaper collection and palette inspiration used through Selene; individual palettes include Catppuccin, Everforest, Flexoki, Gruvbox, Kanagawa, Nord, Rose Pine and Tokyo Night |
| [Simple Icons](https://simpleicons.org) (CC0) | Store/brand icon shapes referenced by the upstream theme notices |

### Data sources and protocols

These are external services or data formats integrated for interoperability, not bundled source code:

- **SubDL** (`subdl.com`) — Arabic subtitle search/download API; API keys stay in the OS credential vault.
- **TheIntroDB** and **AniSkip** — intro/recap/credits/preview skip segment data.
- **Stremio Addons directory** (`stremio-addons.net`) — community addon catalog and discovery endpoints.
- **Metadata and ratings providers** — TMDB, OMDb, Fanart.tv, RPDB, Kitsu, AniZip, Trakt, MDBList, Rotten Tomatoes, Metacritic, Letterboxd, AniList and Kitsu ratings, plus Stremio’s canonical metadata as the primary source.
- **Debrid providers** — Real-Debrid, AllDebrid, Premiumize, Debrid-Link and TorBox.
- **Stremio protocol** — `stremio://`, `magnet:` and addon transport conventions.

### Rust and native libraries

RustyStremio also relies on high-quality open-source crates and native libraries including Tokio, Turso, Axum, reqwest, Moka, serde, zip, mlua, ring, argon2, chacha20poly1305, blake3, keyring, windows-rs/windows-sys, notify, walkdir, arboard, encoding_rs, regex, image, souvlaki, keepawake and discord-rich-presence. Their licenses and notices remain with their respective authors; release SBOMs are generated from the locked dependency graph.

Licenses for bundled upstream material are kept in [`licenses/`](licenses/), [`FFI_SAFETY.md`](FFI_SAFETY.md) documents native invariants, and security expectations are documented in [`SECURITY.md`](SECURITY.md).

---

## License and Disclaimer

RustyStremio is licensed under **GPL-3.0-only** (see [LICENSE](LICENSE)).

RustyStremio is an independent, community-developed project. It is not affiliated with, authorized, maintained, sponsored, or endorsed by SmartCode Ltd (the creators of the official Stremio application). Third-party names, services and trademarks belong to their respective owners. Users are responsible for using add-ons, sources and media in compliance with their local laws and the terms of the services they use.

---

## Disclaimer

RustyStremio is an independent, community-developed project. It is not affiliated with, authorized, maintained, sponsored, or endorsed by SmartCode Ltd (the creators of the official Stremio application). Users are responsible for using add-ons, sources and media in compliance with their local laws and the terms of the services they use.
