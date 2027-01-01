# Changelog

## Unreleased

- **Follow-up completion:** fixed the Downloads **Delete** action (it previously called cancel and never removed jobs); added safe managed-path deletion for finished jobs with two-step confirmation, independent persisted **Wallpaper** override selection in Settings/Theme, keyboard navigation (Up/Down/Enter/Esc) for search suggestions, a top-level search error panel with **Retry**, two-step confirmations for torrent removal, addon uninstall, restore apply and search-history clearing, restored local-library root path validation, fail-closed missing-key guidance and DB reopen/pool tests, plus clearer backup archive encryption wording.
- **Final hardening pass:** replaced the no-op Turso `PRAGMA foreign_key_check` validation with an explicit `foreign_key_list` anti-join validator shared by encrypted migration and streaming restore; failed restores now reopen the live database and reactivate core storage instead of leaving the session without a DB; fixed legacy `F11` hotkey migration shadowing custom player bindings; fixed numeric-only movie titles such as `1917` in RustySubs filename parsing; wired the auth Terms/Privacy links, added a signed-out Calendar sign-in CTA, and added a Retry action for torrent metadata errors. Verified with 367 app tests (365 passed, 2 ignored manual/network tests) and 18 core-env tests.
- **At-rest database encryption:** Turso databases now open with `aegis256` encryption using a random 256-bit key stored in the OS credential vault (`database/encryption-key`). Existing plaintext databases migrate once with checkpointing, row/schema/FK/integrity validation and atomic swap; failures keep the plaintext DB working. Internal plaintext safety snapshots are cleaned after successful migration, restore keeps the active encryption mode, and missing keys for encrypted DBs fail closed. **SECURITY.md** documents the behavior.
- **Build and resource engineering:** added adaptive `-Zthreads=0`, isolated dependency incremental state, `-Dev/-Check/-Fast/-NoLto/-Timings` build-script modes, fixed build-script translation churn, reduced image/network/background churn, coalesced HTTP cache touches, bounded image queues/avatars, throttled local-library rescans and download progress writes, and deduplicated timeout/debrid work.
- **Unsafe/FFI hardening:** added RAII `WakeupGuard` for MPV preview/thumbnail callbacks, fixed taskbar icon/message cleanup and HWND initialization, hardened drag-and-drop storage/`DragQueryFileW` handling, tightened `RmGetList` parsing, documented all `unsafe` sites repo-wide (0 missing justifications), and added `scripts/check-unsafe-safety.ps1`.
- **Modularization:** extracted MPV spatial-audio/OSC code into `playback-mpv/src/actor/spatial.rs` and startup/profile bootstrap helpers into `app/src/startup.rs`, reducing `actor.rs` and `main.rs` size without behavior changes.
- **RustySubs rebuild:** IMDb-first/alias-tolerant SubDL matching, retries/backoff/Retry-After cooldowns, content-deduped Arabic local library, profile-isolated cache, better full-season/range parsing, deferred auto-sync until a subtitle target is confirmed, active-Arabic-track protection, manual F4 reselection, and a clearer panel with Refresh/Fetch now (F4) controls.
- **UI modernization and UX:** redesigned shell/catalog/details/player/downloads/calendar/search/auth/torrent UI with theme-token surfaces, focus/accessibility fixes, delayed static skeletons and poster fade-in, progressive details with preview retention/retry/watchdog, full Profile + Themes **Profile & Appearance** settings redesign with 8 curated Stremio-style presets and live Personalize controls, plus `F11` fullscreen with legacy hotkey migration.
- **Poster/detail reliability:** completed image-slot patching (stream thumbnails, addon backgrounds, torrent/player/event/hover/avatar slots), bounded pending-completion store, delayed detail skeletons, progressive preview data, and profile-switch sync resets for board/calendar/search/addons.
- **stream-server consolidation:** replaced the vendored `vendor/stream-server` copy with a pinned Git dependency on `m7kor/stream-server` (`rev = f28f66f93a60364bb5a25a985fc0de7dd0516fd3`, `package = "server"`, `default-features = false`, `features = ["libtorrent"]`). Removed the entire vendor tree and updated vendor verification notes/scripts; the upstream fork now carries the RustyStremio hardening patches as the single source of truth.
- **Direct-to-Home launch:** removed the startup splash overlay and stopped opening the "Who's Watching" profile chooser on normal launches. The app now resumes the active profile straight into the Home board; the chooser remains as a fallback for broken/missing profiles and through the profile menu. The onboarding/changelog wizard no longer auto-opens (still available via `--onboarding`/`--force-onboarding`).
- **Add-on update center:** installed add-ons are checked in the background against their manifest URLs (bounded concurrency, cache-bypass fetch), outdated add-ons are flagged on their cards with a one-click **Update** action, and the Add-ons page gained **Check updates**, **Update all (N)** and an **Auto-update** toggle persisted in `app_config`. Updates use Stremio Core's `UpgradeAddon` action so order, flags, and account sync stay intact.
- **Useful network speed test:** the speed test now measures latency and download throughput, records results in Performance Lab/diagnostics, and applies a safe 80% download cap by default through the download manager (optional toggle). The operations panel now exposes the watch-region and bandwidth limit fields that previously existed only as hidden properties.
- **Resource efficiency pass:** Tokio is built with a bounded worker pool (2-4 workers, 32 blocking threads), decoded image caches were reduced (24 MiB base + 48 MiB working set, 45 s idle TTL, 1600 px max decode), image/HTTP/streaming cache limits were trimmed (1 GiB image disk, 128 MiB HTTP cache, 4 GiB default streaming cache), image memory is trimmed automatically when Reliability Monitor detects sustained growth, and the default torrent connection ceiling was reduced from 800 to 300.
- **Risk engineering:** operational callbacks were extracted from `main.rs` into `src/operations.rs`; `scripts/build-release.ps1` adds a safe release preflight (detects a running executable, validates the Ed25519 public key, prints size/SHA-256); SQLite now enables `secure_delete`; vendor patch notes and a verification script were added; and the operations module keeps all backup/restore/diagnostics/speed/doctor flows testable and reviewable.

- Repository identity updated to `m7kor/RustyStremio` across Cargo metadata, updater, diagnostics, installer, Flatpak metadata and docs; README fully rewritten with architecture, storage, security, build and upstream credit sections.
- **RustySubs live preview:** preview now reads mpv's observed `sub-text` property, matching the exact on-screen line for external, embedded and remote subtitles (including subtitle delay/voice-sync offsets). Vertical position is reflected in the appearance preview, file fallback previews invalidate on file changes, and the preview timer refreshes at 300 ms while open.
- **RustySubs reliability and resources:** fixed a panic on non-ASCII lines in ASS-like subtitles, scoped library indexes/extracted cache per profile, stopped SubDL candidate downloads when playback changes, capped local subtitle reads, bounded content cache size with hourly GC, made resolution/library index writes crash-safe with backup rotation, and clear failure backoff with cache clearing.
- **Resource efficiency:** coalesced mpv timing state updates to ~10 Hz, throttled media metadata projection to 1 Hz, switched disabled gamepad polling to notification sleep, throttled automatic update checks to once per day, made local media scans incremental and removed stale rows, and avoided redundant subtitle directory scans.
- **Privacy and hardening follow-up:** removed Stremio Core's `analytics` feature from the dependency graph so no analytics module is compiled; added a release-workflow preflight that fails tagged builds when Ed25519 signing keys are missing or mismatched; documented standalone-server token enforcement and the no-telemetry model.
- **Local catalog and backup scaling:** the embedded local add-on catalog now snapshots matching items under the read lock, then searches/deduplicates/sorts outside the lock with bounded `skip`/`limit` pagination (default 100, max 500); backup creation now streams `database.json` directly through the hasher and deflater instead of allocating a second full JSON copy.
- **Streaming backup restore:** restore now streams the archive JSON through a bounded channel into a temporary Turso database, validates checksum, schema, foreign keys and integrity before closing the live database and atomically replacing it (preserving live `settings` and `core_storage`), with a restart prompt afterward instead of mutating an open handle.
- **Torrent seeding removed:** streaming is now strictly playback-only. Torrents pause immediately when a file finishes and after playback stops, inactive engines are removed after 90 seconds, and all seeding controls were removed from the app, server settings, system tray and settings GUI. Existing `seedingEnabled` config keys are ignored.
- **Player fullscreen:** double left-click on the video toggles fullscreen (single left-click still toggles play/pause after the double-click interval); double right-click remains a fullscreen shortcut and single right-click opens the context menu.
- **RustySubs fetch shortcut:** `F4` (rebindable in Shortcuts) now triggers manual Arabic subtitle provisioning for the current playback, bypassing recent-failure backoff and the auto-download preference; the subtitle menu also exposes a Fetch Subtitle button.
- **Download reliability:** downloads now validate `Content-Range` strictly, recover automatically when a server ignores Range and returns 200, fall back to a fresh request on corrupt 206 responses, reject oversized/truncated bodies before touching the completed destination, ignore cancellation while waiting for network chunks, and fsync completed `.part` files before atomic rename; added end-to-end tests for ignored Range, corrupt 206, oversized bodies and cancellation.
- **Signed updater verification:** extracted the release manifest/signature/installer digest pipeline into testable functions and added a keypair-driven end-to-end test covering valid signatures, tampered installers/manifests, wrong keys, missing signatures/keys and unsafe asset names.
- **Add-on rate-limit and metadata resilience:** external add-on subtitle bursts are capped at 16 tracks per playback instead of 200 (with Arabic prioritized), auto-sync only downloads the subtitle track actually selected in mpv instead of guessing from the catalog, remote subtitle downloads are cached in memory for 30 minutes with per-URL single-flight and HTTP 429/Retry-After cooldowns, and metadata/catalog requests retry transient failures and serve stale cached entries when an add-on host is unreachable. Details errors now name the failing add-on host and reason.
- **RustySubs SubDL matching:** relaxed over-strict result matching (accepts duplicate TV/movie rows, TV/series type aliases and Arabic language variants), and manual F4 fetch failures no longer poison the automatic failure backoff.
- **Oversized cache eviction:** the streaming cache cleaner now evicts unprotected single files larger than the configured cache limit instead of skipping them and logging every minute; protected active-stream files still receive a clear eviction warning and remain safe.
- **Retry metadata from the error toast:** failed details loads now offer a **Retry** action that unloads and reloads the metadata request (bypassing Core's cached `force: false` error entries), and Stream Doctor probes installed add-on manifests before reporting so add-on failures are visible even before you open a title.
- **RustyStremio 2.0 foundations:** added a 30-second Reliability Monitor (bounded JSONL journal, process working set/private bytes/CPU/handles/threads, sustained-growth warnings, unclean-shutdown detection), a Performance Lab (per-version startup/session baselines, deterministic CPU/JSON/copy benchmark, regression alerts stored in bounded JSONL history) and a Stream Doctor (streaming-server, cache, disk-space, add-on, download and stability checks saved for support bundles, invoked from Backup & Diagnostics).

## RustyStremio Rebirth - 2026-12-31

### Rebrand & packaging

- Renamed the project, Rust workspace package, desktop binary, Windows installer, shortcuts, AppUserModelID, Linux packages, Flatpak metadata and docs to **RustyStremio**. The legacy Windows executable name and registry entries are cleaned up by the installer, while the `stremio://` and `magnet:` protocol handlers remain compatible.
- Unified every application, tray, window, installer, crash/recovery and Flatpak icon around the supplied `app.ico` artwork; regenerated the UI wordmark, symbol and flatpak icon assets from it.
- Added automatic first-launch migration from `%LOCALAPPDATA%\stremio-native` to `%LOCALAPPDATA%\RustyStremio` (atomic directory rename with staged recursive-copy fallback) and kept OS credential vault identifiers and existing database/storage keys compatible. `RUSTYSTREMIO_DATA_DIR` is supported alongside the legacy `STREMIO_DATA_DIR` variable.
- Updated Windows/Linux release packaging, automatic-updater asset selection (with transitional fallback for older installer names), portable archive layout (`RustyStremio/RustyStremio.exe`), SBOM/release-note generators and CI workflows for the new names.

### RustySubs - native Arabic subtitles (MySubs-inspired)

- Added a native Rust subtitle subsystem (`app/src/rustysubs/`) implementing the core MySubs Desktop workflow without Python, Node or Tk runtime dependencies: SubDL Arabic search, candidate ranking, ZIP inspection, subtitle assessment/quality grading and caching, plus optional organized saving under `Shows/` or `Movies/` with no-overwrite guarantees and path-traversal protections.
- Added a read-only local subtitle library for `.srt`, `.ass`, `.ssa`, `.vtt` files and ZIP archives with filename parsing for title/year/season/episode, content quality scoring, archive entry limits, persistent indexing and title/alias/source-aware ranking.
- Added playback auto-provisioning that selects a matching local Arabic subtitle first and falls back to a validated SubDL download, adds/selects the subtitle in mpv, and reports live status in the player. The SubDL API key is validated before storage and kept in the OS credential vault (`provider/<profile>/subdl`).
- Added voice-based subtitle timing analysis: extracts 16 kHz mono PCM with ffmpeg from local or loopback playback (with embedded-server token header), computes 50 Hz energy VAD marks, correlates them with subtitle cue marks over a ±10 second window, and falls back to the existing embedded/external subtitle sync when needed. Added a persistent **Voice sync** toggle in the player subtitle menu and RustySubs panel.
- Added the **RustySubs** management panel with SubDL connect/disconnect, auto-download/prefer-local/save-to-library/voice-sync toggles, native folder picker roots, rescan, indexed subtitle list and status feedback. It is reachable from the topbar, player subtitle menu, Settings and the command palette (`Ctrl+K`).
- Added unit tests for subtitle decoding/assessment, SubDL link sanitization and scoring, local library parsing/matching, no-overwrite organizer behavior, VAD/correlation alignment, and an opt-in live SubDL integration test (`SUBDL_API_KEY` environment variable only).

This file records notable changes to RustyStremio (formerly Stremio Native) relative to the initial source snapshot.

## 1.2.1 - 2026-12-31

### Fixes

- **Windows release startup crash:** Fixed the `v1.2.0` release-only `0xC0000005` crash in the `stream-server` thread during libtorrent session creation. MSVC 14.52 (Visual Studio 2026) miscompiled `libtorrent::aux::filter_impl<address_v6::bytes_type>::empty()` into an aligned `vmovaps` load from the 4-byte-aligned `std::array<unsigned char, 16>` key inside a `std::set` node, faulting at `ip_filter::empty()`. The libtorrent vcpkg overlay now replaces byte-array equality comparisons in `ip_filter.cpp` and `enum_net.cpp` with scalar volatile-byte loops, and the Windows/Linux vcpkg cache keys were bumped so release builds compile the patched library instead of reusing a pre-patch archive. The fault instruction was confirmed by disassembling the published `v1.2.0` binary and the patched libtorrent sources compile cleanly with the pinned MSVC toolchain.
- **Updater compatibility:** The new installer accepts the silent flags used by the in-app updater (`/SILENT`, `/VERYSILENT`, `/DIR=`, and ignores Inno-only switches) and performs a silent install/relaunch with no window flash.
- **No console windows on Windows:** The installer now uses the Windows GUI subsystem and the app launches it with `CREATE_NO_WINDOW`. All stream-server helper processes (`ffmpeg`, `ffprobe`, `curl`, YouTube tooling, and update helpers) are spawned hidden on Windows so downloads, playback, probes, and updates never flash a terminal window.

### Features & Enhancements

- **Direct-to-Board startup:** The app now paints the main shell (Board with loading skeletons) on launch and resolves login routing only after the first profile projection, eliminating the repeated login/"Authenticating..." flash for signed-in users.
- **Player episode details:** Player titles now consistently show the series name, season/episode code, and episode title (for example `Over the Garden Wall · S1E1 · The Old Grist Mill`) instead of only the series name. This also works when an addon sets `defaultVideoId`, and falls back to `SxEy` parsed from the selected video id while metadata is still loading.
- **Stremio Addons directory button:** Added a distinct gradient banner-button at the top of the Add-ons page that opens `https://stremio-addons.net/` in the browser.
- **Global feedback & Undo:** Added a non-blocking, single-slot toast system with info/success/error states, action buttons, automatic dismissal, identical-message cooldown/deduplication, and concise user-facing errors. Library removals (Library page, Details, Discover) and Addon uninstalls now offer a timed **Undo**; copy stream/magnet/addon/share links and queued downloads confirm success; previously invisible non-auth errors now surface as error toasts instead of being stored only for the login screen.
- **Onboarding & Downloads polish:** Added an explicit visible **Skip** control to onboarding and replaced the Downloads loading text with layout-preserving skeleton rows.
- **Removed onboarding background music:** Removed the embedded onboarding MP3 and the Rodio audio playback dependency so the app launches silently and ships a smaller executable.
- **Global Command Palette (`Ctrl + K`):** Added a keyboard-first command palette overlay with fuzzy search over navigation targets, actions (`Keyboard Shortcuts`, `Toggle Fullscreen`, `Play Link from Clipboard`, `Theme Studio`, `Switch Profile`), every one of the 37 themes (`Theme: Selene · Tokyo Night`, `Theme: Matte Black`, ... apply instantly with wallpaper), and the user's Stremio library, plus a fallback "Search Stremio" action. Arrow keys/Enter/Escape are handled globally while the palette owns the keyboard, and `Ctrl + K` is exposed as a customizable global hotkey. Changing tabs from the palette now also leaves Theme Studio and correctly navigates Anime/Kids discovery tabs.
- **Portable Windows edition:** Added marker-based portable mode (`portable.flag` beside the executable stores all data under `data/`, keeps single-instance state local, and disables automatic background update installation). The Windows release pipeline now builds and uploads `stremio-native-v<version>-windows-x64-portable.zip` with a README-PORTABLE.txt guide.
- **Hydra-style native installer:** Replaced the stock Inno Setup wizard with a dedicated Rust + Slint installer (`installer/`): modern frameless dark UI with branded left pane, glass content card, "Delete content from previous installations" option, desktop shortcut and launch-after-install toggles, stage progress, checksum-verified embedded payload (ZIP appended with SHA-256 footer), uninstaller slice, Start Menu/Desktop shortcuts, `stremio://` protocol registration, and Add/Remove Programs uninstall entry with an optional data-removal uninstall UI. Upgrading from the old Inno installer migrates owned shortcuts and removes the stale Inno uninstall entry; the uninstaller removes itself safely after the UI exits.
- **Selene theme collection (37 presets):** Imported all 23 Selene palettes (Selene, Catppuccin Latte, Catppuccin, Ethereal, Everforest, Flexoki Light, Gruvbox, Hackerman, Kanagawa, Last Horizon, Frost, Lupine, Matte Black, Miasma, Nord, Osaka Jade, Retro 82, Ristretto, Rose Pine, Solitude, Tokyo Night, Vantablack, White) alongside the 14 built-in themes. Theme Studio now has a visual gallery with live mini previews, semantic status colours, family/mode metadata and filtering; preset application persists every derived token (including status, title bar, skeleton and overlay colours) and startup restores both canonical and alias theme properties plus the background gradient.
- **Curated profile avatars:** Bundled a hand-picked 34-avatar selection (Selene favorites plus bonus avatars) in a build-time archive (no loose asset directory required), with compact downscaled copies to keep the binary and memory footprint low. The profile editor includes a virtualized avatar grid with a selected-state highlight, clicking an avatar opens the gallery, and Settings has a Personalize hub to change the active profile picture instantly. Profile cards, the title bar, profile menu, picker and Settings all render the chosen avatar, persisted per profile.
- **Who's Watching profile chooser:** Replaced the small profile list modal with a full-bleed "Who's Watching" launcher matching the reference layout: theme wallpaper (ship-at-sea fallback), centered heading, large circular avatar with an accent ring, circular Add button, and fully functional bottom controls (`F2 Edit profile`, `Del Remove`, power button, `Click Select`). The chooser is the first screen on launch and every control works there, including Add/Edit navigating to the right Settings form, Remove refreshing the chooser in place, and Quit; selecting a profile goes straight to the Board. It reflects the stored theme wallpaper before the first click, supports keyboard and gamepad navigation, and profile management requires no PIN.
- **Engineered fullscreen controller:** Unified F, F11, the title-bar menu, player overlay, command palette and gamepad fullscreen through one controller that preserves and restores windowed position/size/maximized state, targets the window's current monitor, syncs with native `Resized`/`Focused` events, and makes the "Escape key exits fullscreen" setting persist through `app_config`.
- **Native gamepad / controller support:** The existing "Enable gamepad support" setting now activates a real controller backend using Windows.Gaming.Input (Xbox/PlayStation/generic controllers) with a dynamic XInput fallback (`xinput1_4/1_3/9_1_0`). D-pad/left stick navigate (direct picker navigation, Tab traversal outside overlays, arrows in the player), A selects, B backs, Y toggles fullscreen, X opens the gamepad guide or toggles playback, LB/RB cycle tabs, Start opens the command palette, and the right stick/triggers seek and adjust volume in the player. Only the foreground window receives synthetic keyboard input; the poller sleeps when disabled or no controller is connected, and Settings shows live connection status.
- **Personalize hub in Settings:** Settings now opens with a full-width Personalize card that combines the active profile picture (click to open and pick from the avatar gallery), an inline **Rename** action for changing the profile name, a Theme & Wallpaper preview and quick Selene theme buttons. The card stretches responsively, the active name and avatar update everywhere immediately, and one click applies a palette, wallpaper, and tokens across the shell and chooser. A new **Name updated** / error path validates names with the same 1–48 character rule as profile management.
- **Selene wallpapers & 37-preset catalog:** Every Selene theme preset now has its own default wallpaper (22 compressed 1600x900 JPGs) embedded in a build-time archive, so colors, vibe, and background change together. Theme Studio is reorganized with presets first, a wider catalog sidebar, a full-width live preview canvas, and working corner-radius/glow controls; the full catalog includes 23 Selene palettes and 14 built-in themes.
- **Parental controls & PIN removed:** Removed the Owner PIN, profile role/PIN inputs, PIN-gated backup and community-addon unlock flows, and playback parental blocks. Existing databases are normalized on startup (clearing stored PIN hashes, converting Kids profiles to Standard, and assigning the default avatar), and no PIN UI remains anywhere in the app.
- **Readable settings & solid cards:** The app shell uses a stronger wallpaper overlay and Settings uses a solid panel with solid card surfaces so text stays readable over themed wallpapers. Profile management rows/forms were rebuilt with full-width layouts, clearer typography, and instant avatar selection.
- **Failed-startup fixes & DB normalization:** Existing databases now run an unconditional profile normalization pass on every startup so updated databases pick up the default avatar, cleared PIN hashes, and Standard roles without waiting for a schema bump. The previously broken temp-profile data was removed from the live database, leaving the user's single profile intact.
- **Settings shell redesign:** The Settings page is now fully opaque for readability, centers its content column, and adds a branded sidebar header plus icon navigation with accent-selected pills. Section titles use an accent bar and divider, the signed-in account row is a solid card, and the Personalize card uses responsive full-width columns with all 9 quick Selene themes (including White) and an inline avatar gallery that shows all 34 curated avatars at once.
- **Command palette shortcuts & discoverability:** Added a compact search icon trigger in the top bar matching the other title-bar controls, kept the `Ctrl+K` chord working even while a text field owns the IME/editing session (for example right after renaming a profile or using the top search box), and added a physical-key fallback plus control-character normalization so Windows `Ctrl+letter` key events always match configured hotkeys. Legacy `hotkeys.json` files without an entry for the new command palette are backfilled from defaults.
- **Core storage concurrency & clean shutdown:** Core storage now opens an independent Turso connection per operation instead of sharing one connection across concurrent tasks; overlapping reads/writes no longer fail with `Env(StorageWriteError("concurrent use forbidden"))` during profile switches, and shutdown clears the shared database slot without waiting on queued leases (clean app exit).
- **Theme Studio responsive preview:** The live preview canvas now fills the right pane, clamps both preview columns to half the available width, keeps all four preview tabs visible at 1280px, and sizes the demo controls/library cards to fit without horizontal overflow. The preview ScrollView fills remaining height instead of overlapping the header.
- **Theme Studio / Anime tab fix:** Theme Studio now uses its own virtual view instead of overloading the Anime tab index, so opening Anime/Kids/Movies/Shows discovery never renders Theme Studio or highlights the wrong sidebar item. Discovery tabs (Discover, Movies, Shows, Anime, Kids) all highlight the Discover sidebar entry, and closing Theme Studio returns to the tab you opened it from.
- **Robustness & test coverage:** Added startup normalization tests (PIN hashes cleared, Kids roles converted to Standard, missing/blank avatars replaced, valid custom avatars preserved, idempotent reruns), theme-catalog integrity tests (37 unique presets, 23 Selene palettes, unique IDs/names), and archive coverage tests proving every preset's wallpaper is embedded. The startup chooser handles Add/Edit/Remove/Quit without deadlocking startup, and quick profile mutations validate input before persisting.
- **Metadata & details reliability:** Fixed a cache-revalidation lock contention that could leave metadata stuck on `Loading` and keep movie, series, and episode details as a skeleton forever. Details now stop loading and explain failures when every metadata provider returns an error, hover/discover preview play actions load metadata, reopening previews retries correctly, profile switches reset per-title state, the series Back arrow returns to the episode list, and manual episode selection updates the active episode header.
- **Full UI/UX audit fixes:** Add-ons search filters live, command palette search executes real searches and library results open details, topbar search suggestions open the selected title, the command palette scrolls with keyboard selection, the profile picker scales cards to fit any profile count, the splash progress no longer loops, Theme Studio supports Escape and locks global tab hotkeys while open, and font family/UI scale/radius/glow/gradient-stop edits persist across restarts.
- **Broader hardening from project audit:** Profile deletion now captures and removes integration/download vault secrets before SQLite cascade deletes their rows. Pre-migration database snapshots are sanitized to remove legacy plaintext tokens and PIN hashes. Backup restore rejects download destinations outside the managed downloads folder, forces restored jobs to start paused, and only restores vault references owned by the restored profiles. External data-export/Trakt links use the safe HTTP(S) opener, raw tokenized add-on/subtitle URLs are no longer logged, diagnostics fully redact sensitive header values and URL fragments, profile switches are serialized with generation checks, shutdown always closes the database even after playback/server errors, startup storage read errors no longer overwrite data with defaults, and debrid availability writes re-check their source generation under lock.
- **Final audit cleanup:** Core storage now uses a bounded connection semaphore with drained shutdown before the WAL checkpoint, HTTP cache misses are single-flighted and persisted before releasing waiters, cache revalidation deletes 404/410 entries, and the stream-server cache cleaner uses a non-blocking event channel with live active-download protection checks. Windows applies a protected current-user/SYSTEM DACL to data directories and sensitive files in both installed and portable modes. All remaining hidden PIN/owner-PIN callback/property plumbing and the legacy Kids profile role were removed from the UI and runtime model (legacy database rows are still normalized safely at startup).
- **Security & privacy hardening:** Passwords are cleared from the login form immediately after submission and never persisted. Logout now clears cached provider secrets and removes the Stremio session token from the OS credential vault; switching to a signed-out profile also clears any stale vault entry. Legacy plaintext Stremio tokens in `profile_core_storage` are proactively migrated to the OS vault for every profile at startup, and a missing vault entry now transitions cleanly to a signed-out profile instead of failing. Core error events are converted to clean, length-limited user messages without leaking internal debug payloads or tokens. Backups redact plaintext Stremio auth keys and PIN hashes from `database.json` (including sanitizing legacy backups on restore), diagnostics redact more credential-bearing headers/keys, Unix data directories/files use owner-only permissions, and diagnostic archives are created with exclusive random temp names.
- **Clean login transitions:** Profiles without a Stremio session now dispatch `Logout` directly instead of sending an empty token request, and the UI suppresses raw `Session does not exist` / `UserNotLoggedIn` API debug payloads so switching to a signed-out local profile shows a clean login screen.
- **Fast local build profile:** Added `[profile.fast]` (release-like optimization without ThinLTO, opt-level 1, incremental, no debug info) for rapid UI iteration: `cargo build --profile fast -p stremio-native --bin stremio-native`.
- **New project icon:** Replaced the application/installer icon, tray/window/header branding, installer hero artwork and in-app symbol with the supplied purple-blue gear/play "S" artwork in a multi-resolution Windows ICO (16-256px) and optimized transparent PNGs.
- **Lower resource footprint:** Selene avatars are stored as compact downscaled copies in the embedded archive and decoded lazily at the size each surface needs, profile thumbnails use a reduced 80px cache for the avatar grid, the gamepad poller avoids idle wakeups, and profile avatar caches are bounded rather than retaining every decoded size forever.

## 1.2.0 - 2026-12-31

### Security hardening & engineering

- **Default-deny stream-server auth allowlist:** Configuring a token now protects every route except an explicit read-only allowlist (`/`, `/heartbeat`, torrent stream playback `/{hash}/{idx}`, and subtitle proxy/sidecar routes). Newly added control routes can no longer ship unauthenticated by omission from a sensitive-path blacklist.
- **Mandatory standalone token:** Standalone `server` runs without `STREMIO_SERVER_AUTH_TOKEN` now generate a 256-bit token and persist it in `<config-dir>/auth-token` (owner-only on Unix) instead of serving control routes without authentication.
- **Session lifecycle:** Added a periodic archive/NZB session reaper plus pruning before idle checks so abandoned sessions release resources and no longer block idle-time updates.
- **In-process router freshness:** `stream-server` now exposes a state/security generation counter; `core-env` rebuilds its cached in-process router when the server state changes instead of pinning the first router forever.
- **Sidecar subtitle auth:** The client now attaches `x-stremio-token` when requesting `sidecarSubtitles` from the embedded server.
- **Release SBOM:** `scripts/generate_sbom.py` produces a deterministic CycloneDX 1.5 SBOM from `Cargo.lock`, included in signed release assets.
- **Local library performance:** `item_by_id` now queries only the requested row instead of loading the whole library, and sidecar subtitle discovery lists each media directory once per call instead of once per video.
- **Archive extraction cap for sync readers:** The 8 GiB decompression-bomb limit now applies to both async and sync archive writers (7z/RAR paths included).
- **Database connection pool:** Replaced the single global Turso connection guard with a bounded pool (`app/src/db_pool.rs`, 4 connections by default, configurable via `STREMIO_DB_POOL_SIZE`, max 8, 5s busy timeout). Independent reads/writes can proceed concurrently, and shutdown drains all leases before the WAL checkpoint.
- **Modular playback internals:** Split `playback-mpv/src/actor.rs` into focused `actor/{nodes,options,properties,silence,subtitles}.rs` modules and documented/bounded MPV node parsing (`MAX_MPV_NODE_LIST_ENTRIES`, validated key/value arrays) with malformed-node tests.
- **Modular integration layer:** Split `app/src/mpv_integration.rs` into `mpv_integration/{callbacks,events}.rs`, cutting the root module by over half while keeping the public bridge API unchanged.
- **Download transfer fault-injection tests:** Extracted the HTTP response-to-`.part` pipeline into `transfer_response_to_part` with a `TransferControl` observer, and added local-server tests for full completion, truncated bodies retaining `.part`, ranged resume, and paused transfers.
- **Unsafe-op enforcement & FFI inventory:** The desktop binary now denies `unsafe_op_in_unsafe_fn` alongside `playback-mpv`, and `FFI_SAFETY.md` documents the native ownership/null/bounds invariants for libmpv, taskbar subclassing, drop targets, and callbacks.

## 1.1.2 - 2026-12-30

### Critical playback, security & proxy fixes

- **C1 (Scoped loopback auth token without leakage):** Forwarded `x-stremio-token` from `playback-mpv` (`load_file_options`) using libmpv `%len%` escaping strictly for embedded stream-server protected routes (`/proxy`, `/ftp`, `/zip`, `/rar`, `/7zip`, `/tar`, `/tgz`, `/nzb`, `/yt`, `/hlsv2`). External HTTP/HTTPS subtitle URLs are routed through the header-stripping `/subtitles.<ext>?from=...` proxy during those sessions so the token never leaves `127.0.0.1`.
- **C2 (Subtitles regression):** Restored unauthenticated `GET` access for read-only subtitle endpoints (`/subtitles*`, `/{hash}/{idx}/subtitles.*`) while keeping SSRF DNS pinning, Origin/Host checks, and auth protection on metadata endpoints (`/subtitlesTracks`, `/opensubHash`).
- **C3 (Streaming timeouts):** Separated `connect_timeout` and idle `read_timeout` from total request timeout in `net_security::safe_stream_with_redirects` for `proxy` and `ftp` HTTP streams, and replaced `curl --max-time 30` with `--connect-timeout 15 --speed-limit 1024 --speed-time 30`.
- **C4 (HLS proxy routing in Axum 0.8):** Explicitly mounted `/proxy`, `/proxy/`, and `/proxy/{*rest}` so rewritten `/proxy/?d=...` URIs match instead of returning `404`, verified by real `axum::Router` integration tests.
- **C5 (Archive streaming limits):** Switched archive downloads to `safe_stream_with_redirects` (30s idle read timeout instead of 60s total cut) and raised the disk-backed limit from 512 MiB to 4 GiB with clear logging.
- **H1 (Debrid resolution & IP privacy):** Implemented Real-Debrid (`addMagnet -> selectFiles -> info -> unrestrict/link`), AllDebrid (`magnet/upload -> magnet/status -> link/unlock`), TorBox (`createtorrent -> mylist -> requestdl`), and Premiumize `content[]` parsing honoring `file_idx`, forwarded `file_idx` in `resolve_explicit_selection`, and stopped silently falling back to direct P2P torrent when an enabled Debrid provider fails.
- **Hardening:** Made `image_cache::client()` fail closed (removing `.unwrap_or_default()` SSRF fallback), upgraded Lua plugin instruction watchdog from `set_hook` to `set_global_hook` so coroutines cannot bypass the budget, and refused unsigned auto-updates in release builds when `STREMIO_UPDATE_PUBLIC_KEY` is missing.

### Linux release build fix

- Fixed recurring `exit code 143` (VM out-of-memory kill during ThinLTO linking on `ubuntu-latest`) in `.github/workflows/release.yml` by freeing unused runner toolcaches, enabling a 10 GB swapfile, setting `CARGO_PROFILE_RELEASE_LTO: "off"`, `CARGO_PROFILE_RELEASE_CODEGEN_UNITS: "4"`, `CARGO_BUILD_JOBS: "2"`, and `-Wl,--no-keep-memory`.

## 1.1.1 - 2026-12-30

### Player & details UX

- Made the subtitle **Style** column optional via Settings (hidden by default; popup adapts cleanly between 3 and 4 columns) and preserved the toggle across Style Reset.
- Redesigned the **Skip Intro** pill as a compact, translucent bottom-right pill (`Skip Intro [Tab] ›`) that stays out of the viewer's way.
- Fixed stale artwork/metadata persisting when switching between series on the Details page by clearing presentation state and matching fallback `request.path.id` metadata keys.
- Added active stream filter reset chip (`×`) and `"Filtered · N"` count badge, and promoted quality filter state into `app.slint` so it resets cleanly between titles.

### Architecture & maintainability

- Modularized `app/src/mpv_integration.rs` from 6,107 lines down to 3,697 lines (**-2,410 lines / -39.5%**) into focused, one-way DAG modules: `mpv_episodes.rs`, `mpv_render.rs`, `mpv_ui_sync.rs`, `mpv_session.rs`, `mpv_core_sync.rs`, and expanded `mpv_subtitles.rs`.

### CI, security & release engineering

- Fixed Linux-only `dead_code` warnings in `app/src/updater.rs` (`ReleaseAsset`, `UPDATE_SIGNING_PUBLIC_KEY`, `MAX_SIG_BYTES`, `is_safe_release_component`).
- Unified all repository links in `README.md` and `app/src/models/onboarding.rs` to `m7kor/RustyStremio`.
- Hardened `.github/workflows/release.yml` with `CARGO_BUILD_JOBS: "2"` and explicit `timeout-minutes: 60` for Linux and Windows release builds, and added `SHA256SUMS.txt.sig` to `scripts/generate_release_notes.py`.

## 1.1.0 - 2026-12-30

### Security, auto-update signing, and dependency upgrades

- Added mandatory Ed25519 manifest signature verification (`SHA256SUMS.txt.sig`) for auto-updates when `STREMIO_UPDATE_PUBLIC_KEY` is configured at build time, with automated release signing in GitHub Actions.
- Hardened embedded `stream-server` security (CSRF/Origin/Host checks, sensitive path protection, atomic owner-only settings writes, `btProxyPassword` OS keyring migration with safe fallback, `panic = "unwind"`, and removal of `unsafe set_var("PATH")`).
- Hardened client downloads, backups (`zeroize`), Lua plugin sandbox, image cache SSRF guard, external player URL checks, and ZIP archive extraction (`enclosed_name()`, symlink rejection, and size limits).
- Removed `self_update`, replaced `sevenz-rust` with `sevenz-rust2`, upgraded `zip` 9.10.1, `quick-xml` 0.43.0, `tao` 0.37.3, `librqbit` 9.1.0, `zbus` 5.19.2, `zvariant` 5.15.2, `zstd` 0.14.6, `tiny_http` 0.12.2, and `ab_glyph` 0.2.33, achieving a green `Security Audit` (`cargo-audit` + `cargo-deny`).
- Updated pinned Windows MPV runtime in `mpv.lock.json` to `20261210` (API `2.7`, compatible with `2.5+`) and fixed Cargo profile directory detection in `playback-mpv/build.rs`.

### Streams sidebar and player UX

- Redesigned the details streams sidebar with structured, emoji-free `StreamDisplayMeta` cards (`clip: true`, quality-colored accent bars, aligned fixed provider/quality tiles, spec chips, SVG metadata bar, fixed top-right score badge, smooth hover play overlay, quick quality filter chips `All` / `4K` / `1080p` / `720p` / `SD`, and wider `33.5 * unit` layout).
- Added double right-click on the player video surface to toggle fullscreen without flickering the single right-click context menu.

### Subtitles and drag-and-drop

- Added drag-and-drop subtitle loading during playback via `window_hooks::register` without affecting existing `.torrent` file drops.
- Dropped subtitles are activated immediately, grouped under `"Other"` in `Subtitles Languages`, listed by filename in `Subtitles Variants`, deduplicated on repeated drops (including VobSub `.idx`/`.sub` pairs), available for delay/size/position and secondary subtitle selection, and scoped to the current episode only.
- Unlocked the player Subtitles button when no tracks are loaded yet and added an `"Add Subtitle File…"` native Windows file picker (`IFileOpenDialog`) routing through the same `"Other"` loader, with a clear toast message if a subtitle is dropped before video loading finishes.
- Added a bounded 8-in-flight external addon subtitle queue in `playback-mpv` with cancellation on source change/stop, URL deduplication, and preferred-language prioritization (preferred language, then English, then remaining tracks) so large subtitle bursts never overflow the command queue or show `"Playback unavailable"`.
- Supported text and image subtitle extensions verified against the bundled `libmpv`/FFmpeg build (case-insensitive, with Arabic UTF-8 and Windows-1256 auto-detection and Unicode/space paths): `srt`, `ass`, `ssa`, `vtt`, `sub` (MicroDVD, SubViewer, and VobSub with companion `.idx`), `idx` (requiring companion `.sub`), `sup` (PGS), `smi`, `sami`, `mpl2`, `lrc`, `scc`, `stl`, `jss`, `rt`, `pjs`, `aqt`, `mks`, and `txt`.
- `.ttml` and `.dfxp` are not supported by the bundled FFmpeg demuxer; dropping them shows a clear toast message suggesting conversion to `.srt`.
- Known limitation: `winit 0.30` does not support file drag-and-drop on Wayland; drag-and-drop works on Windows and Linux under X11 (or XWayland).

### Torrent details page and magnet/file handling

- Added a custom Windows `IDropTarget` handling `UniformResourceLocatorW`, `CF_UNICODETEXT`, and `CF_HDROP` so browser-dragged `magnet:` links, `.torrent` files, and subtitle files all work together; non-Windows platforms support `Ctrl+V` outside text inputs.
- Replaced the compact picker modal with a full `TorrentDetailsPage` matching Stremio's details layout, powered by a unified flow for dropped `.torrent` files (`POST /create` with hex `blob`), dropped `magnet:` links, and `magnet:` / `MAGNET:` links pasted into the global Search bar.
- Added best-effort `Cinemeta` matching (cleaning release names and years) for logo, backdrop artwork, description, rating, genres, cast, episode titles/dates, `ENDED` badge, and passing `meta_request`/`subtitles_path` so addon subtitles work automatically on torrent episodes.
- Added season navigation, live file search, live peers/speed/progress polling, natural and `(season, episode)` sorting, non-video/sample filtering, single-video auto-play, safe cancel (never removes pre-existing torrents in `/list`), and player playlist integration for Next Episode.

### Skip intro/outro and Tab hotkey

- Added configurable `SkipSegment` hotkey defaulting to `Tab` (with legacy `hotkeys.json` backfill) and `"Tab"` hint on the player skip button, respecting `tidb_show_*` settings.
- Unified skip priority (`TheIntroDB` -> `AniSkip` -> embedded chapters -> silence detection) with anime `OP`/`ED`/`NCOP`/`NCED` marker matching and duration sanity guards.
- Added `stremio-community-v5`-style silence-skip fallback (`silencedetect` + `nullsink,color` blackout + mute + `100x` speed via native `af`/`vf add/remove`, safe state restoration on cancel/timeout/EOF), enabled by default with a hidden button until a segment is active or scanning.
- Migrated `TheIntroDB` endpoint from deprecated `/v3/media` to `/v4/media`.

### UI and text input improvements

- Fixed `Ctrl+C`/`Ctrl+V`/`Ctrl+X`/`Ctrl+A`/`Ctrl+Z`/`Ctrl+Y` inside Slint `TextInput` (`vendor/i-slint-core`) to support uppercase/CapsLock, ASCII control characters, and Arabic keyboard layout keys, and added a right-click context menu (`Cut`, `Copy`, `Paste`, `Select All`) to `StremioTextInput`.
- Added an `ENDED` diagonal badge on catalog posters for finished series (and a pill badge in `TorrentDetailsPage`) based on `release_info` end year.

## 1.0.6 - 2026-08-14

### Browsing, discovery, and metadata

- Added a hover trailer popup to Board, Discover, Library, and Search cards. After a configurable delay (1.2 seconds by default), it shows a muted live trailer, title metadata, genres, rating, poster, mute control, full-play action, and library toggle; a persistent bounded MPV worker stops and generation-cancels stale previews when the pointer leaves.
- Added cached Rotten Tomatoes, Metacritic, Letterboxd, AniList, and Kitsu rating badges to movie, series, and anime details, with stale-result rejection when navigation changes while requests are in flight.
- Added optional MDBList metadata enrichment with vault-backed API-key configuration, provider attribution, and score normalization across MDBList's aggregate and per-source rating formats.
- Improved media branding and playback context by refreshing cached logos on Details, Discover, and Player surfaces, preferring canonical library or metadata titles, and including episode names plus season/episode numbers in series player titles.
- Improved stream ranking and presentation by extracting missing seeder counts and file sizes from addon names and descriptions, using them for Smart, Smallest, and Seeders ordering, and displaying a consistent two-line stream summary.

### Addons and integrations

- Added a separate Stremio Addons directory tab using the public `api/v0` list and rising endpoints, with search, media-type, category, NSFW, and sort filters, deterministic pagination, trusted configuration links, and visible provider attribution.
- Added explicit Webhook endpoint, Telegram chat ID and bot-token fields, reveal/hide controls for secrets, and MDBList to the native integrations manager while keeping credentials in the operating-system vault.
- Added three automatic retries for transient addon catalog failures, covering transport errors and HTTP 408, 429, and 5xx responses with 250 ms, 500 ms, and 1 second backoff; catalog rows remain loading and show the existing error only after all four total attempts fail.

### Playback and audio

- Added Disabled, Omniphony 3D, Binaural HRTF, and 7.1 Virtual Surround audio modes with automatic capability checks, fallback reporting, persistent settings, and audio-track reselection after live mode changes.
- Added the full Omniphony spatial-audio control surface for speaker or headphone output, measured, synthetic, parametric, PRTF, and SOFA HRTFs, listener geometry, air absorption, early reflections, room dimensions, late reverb, OSC head tracking, live parameter updates, and recentering.
- Added runtime-selectable libmpv loading through `STREMIO_MPV_RUNTIME` or an adjacent Omniphony bundle, with API/symbol validation, liborender ABI probing, build identification, and safe fallback to the pinned linked runtime.
- Routed YouTube streams back through their watch URLs and configured MPV's `ytdl_hook` with the bundled `yt-dlp`, allowing adaptive video and audio renditions instead of the streaming server's low-resolution progressive redirect.
- Fixed passive seekbar hover so timeline previews load while moving the pointer without clicking or dragging.
- Improved timeline previews during heavy playback with hardware copy-back decoding when enabled, automatic software fallback, and one revision-cancellable retry for transient source, seek, or screenshot failures.
- Improved remappable player shortcuts with physical-key release tracking, repeat-while-held behavior for seeking, volume, subtitle, and speed adjustments, Space-key normalization, and tap-versus-hold temporary double-speed playback.

### Customization and desktop interface

- Added a live Theme Studio with searchable semantic color tokens, 14 presets, typography and layout controls, and previews for featured media, streams, player controls, library cards, form controls, and addons; color and preset changes are persisted and can be reset safely.
- Rebuilt the color editor with solid, linear-gradient, and radial-gradient modes, up to five editable stops, angle and reversal controls, alpha plus Hex/RGB/HSL entry, a Windows screen eyedropper, and persistent saved colors and gradients.
- Replaced the stock Windows tray menu with a themed, DPI-aware Slint popup that exposes window, Settings, logs, update, install, and quit actions, dismisses like a native menu, survives Explorer restarts, and remains backed by the standard native tray on other platforms.
- Refined onboarding, authentication, settings, profiles, integrations, and Downloads to use the expanded semantic theme and native form controls; profile creation now presents name, role, and optional PIN fields explicitly, while download actions reflect cancellable, resumable, and terminal states.

### Performance, reliability, and diagnostics

- Serialized application access to the shared Turso connection across complete queries, cursors, and transactions, eliminating `concurrent use forbidden` races across downloads, profiles, integrations, local-library, configuration, secure-settings, backup, and logging work.
- Added bounded database-lock recovery: Stremio identifies confirmed lock owners with Windows Restart Manager or `lsof`, prompts before terminating them, rechecks ownership before acting, and retries initialization without blocking async worker threads.
- Corrected shutdown WAL checkpoint handling by consuming the status row returned by `PRAGMA wal_checkpoint(TRUNCATE)` and reporting completed, busy, failed, or timed-out outcomes without racing active database work.
- Changed bundled stream-server playback to return `200 OK` or `206 Partial Content` without startup byte pre-reads or piece-readiness `503 Service Unavailable` responses; the response body now waits asynchronously for torrent pieces, while genuine reader-open failures return `500 Internal Server Error`.
- Optimized libtorrent 2.1.1 playback with one-shot sparse piece-priority updates, batched piece-presence snapshots, cached disk-read verification, cheaper status polling, deeper high-bandwidth request queues, an immediate peer-connection boost, and a larger disk write pipeline.
- Replaced unbounded debrid and metadata response maps with process-wide bounded Moka caches, shared provider HTTP clients, single-flight fetching, global request limits, response-size caps, credential-aware keys, and explicit invalidation after credential changes.
- Bounded the community-addon response to 4 MiB, its decoded page cache to 8 MiB, and the visible decoded-image working set to 64 MiB while preserving shared image buffers.
- Moved backup archive parsing, decompression, integrity hashing, and secret cryptography off async workers; reduced restore peak allocations with streaming verification and row ownership transfer, and required restore confirmation to match the previewed archive checksum.
- Replaced the unbounded sequential Core channel with a lossless 64-item FIFO on a dedicated small-stack worker, explicit producer backpressure, and direct-runtime fallback if the worker is unavailable.
- Recovered poisoned production details-view mutexes while retaining documented test and Core-runtime invariants.
- Corrected self-update repository and release-tag resolution, selected the newest stable release independently of API ordering, and removed stale staged installers before retrying a download.
- Added a Windows native exception handler that records the exception code, fault address, module, module offset, thread, and timestamp in `crash.log`, and retained Info-level release diagnostics for post-crash investigation.
- Enabled the in-process stream server and connector in the default application feature set, removing the separate server-process hop from standard builds while retaining the explicit feature boundary.

### Build and developer tooling

- Pinned the embedded stream-server dependency to the tested and pushed `f585ab6` revision in the canonical organization repository, replacing the temporary sibling checkout used for Windows integration testing.
- Upgraded the embedded server to libtorrent 2.1.1 and its ABI 100 APIs, including current torrent loading, file layout, peer endpoint, resume-data, magnet, disk-status, and disk-buffer ownership interfaces; Linux CI now builds the checksum-verified static release with matching header-only Boost.Asio configuration, and Windows uses the matching vcpkg overlay.
- Corrected Arch and Fedora runtime dependency names and made both package jobs install and validate their generated runtime dependency lists before producing artifacts.
- Added manual Windows and Linux libmpv runtime workflows that apply the Omniphony decoder/overlay patch and the AVX stack-alignment workaround, audit generated binaries for unsafe aligned vector spills, publish checksums, and upload runtime artifacts plus build logs.
- Switched Windows linking to `rust-lld` with the required static-ICU duplicate-symbol compatibility flags, and moved release builds from serial fat LTO to parallel ThinLTO with optimized build scripts for substantially shorter link and code-generation times.
- Added opt-in Hotpath profiling for application entry points, database and navigation operations, image/thumbnail work, channels, allocations, Tokio, and Reqwest while retaining Chrome traces in profiling builds.
- Updated the workspace dependency set, including Turso 0.7.2, Moka 0.12.16, async-trait 0.1.92, base64 0.23.1, Blake3 1.8.6, futures 0.3.34, HTTP 1.5.0, thiserror 2.0.20, `open` 5.4.1, and pkg-config 0.3.34.
- Integrated the pending dependency updates for rand 0.10.2, ChaCha20Poly1305 0.11.0, and windows-rs 0.62.2, including the rand 0.10 RNG-trait migration, and pinned the cargo-deb installer action to 2.85.4.
- Added the top-level GPL-3.0-only license and standardized author, maintainer, diagnostics, release-package, and Flatpak metadata on the current project identity and contact address.
- Refreshed the README with CI and release badges, v1.0.5 downloads, modern CPU/GPU requirements, the rewrite feedback notice, and an expanded current-feature overview; repository, issue, workflow, and package links now target the `stremio-native/stremio-native` organization repository.

## 1.0.5 - 2026-07-31

### Native player tools and recovery

- Added picture-in-picture using the existing Slint/Winit window, including compact always-on-top presentation, player controls, close interception, and restoration of the previous window state.
- Added A/B repeat markers and validation, episode-aware sleep timers, subtitle-inclusive PNG frame capture with reveal-in-folder support, and Auto, Passthrough, Tone Map, and Disabled HDR modes.
- Added independent primary and secondary subtitle selection with conflict prevention and secondary position/scale controls.
- Added embedded chapter projection and deterministic merging with TheIntroDB intro, recap, credits, and outro segments.
- Added generation-guarded playback recovery that retries the same failed source once, resumes VOD near the last stable position, returns live streams to the live edge, and never selects another stream automatically.
- Added an in-player stream picker that preserves the current media context, playback position, pause state, and subtitle preferences when changing source.
- Replaced fixed player-key dispatch with typed, remappable Winit hotkeys supporting modifiers, hold/release actions, reserved-combination checks, conflict feedback, and input-focus suppression.

### Profiles, credentials, and localization

- Added transactional schema migrations for local profiles, profile-scoped settings and Core storage, integrations, downloads, and local-media indexes, with a timestamped database backup before the first migration and legacy tables retained for rollback.
- Added Owner, Standard, and Kids profiles, Argon2id PIN hashing, failed-attempt throttling, parental decisions, startup profile selection, profile management, and live profile switching without restarting the process.
- Added a platform credential-store abstraction backed by Windows Credential Manager and Linux Secret Service, with no plaintext SQLite fallback.
- Moved Stremio authentication keys behind a vault sentinel during Core storage reads and writes, and added vault-backed storage for integration secrets and signed download sources.
- Added Fluent-based native localization resources for English, Portuguese, and Arabic, including English fallback, locale-aware formatting helpers, pluralization, and RTL layout signaling.

### Streams, debrid, and metadata

- Added deterministic offline stream parsing and Smart, Quality, Smallest, Seeders, and Original ranking modes with positive/negative score explanations and recoverable filtering for suspicious or fake results.
- Added typed Real-Debrid, AllDebrid, Premiumize, Debrid-Link, and TorBox integrations with vault-only credentials, connection/account checks, bounded availability requests, timeouts, and short-lived caching.
- Added incremental metadata-provider interfaces for TMDB, OMDb, Fanart.tv, RPDB, Kitsu, AniZip, and Trakt, with provider attribution and region-aware watch-provider enrichment that cannot block canonical Stremio metadata.
- Added a compatible community-addon adapter with trending/rating ordering, language and type filters, pagination, manifest URL validation, caching, and Owner-PIN gating for adult addons.
- Added Movies, Shows, Anime, and Kids navigation entries as native discovery views while retaining Stremio metadata as the canonical source.

### Downloads and local media

- Replaced browser-only download actions with a native, profile-scoped manager supporting queued, resolving, downloading, paused, completed, failed, and cancelled jobs.
- Added HTTP Range resume, `.part` recovery, atomic completion, two-job concurrency, bandwidth limits, vault-backed source data, restart recovery, collision-safe filenames, and subtitle sidecars.
- Added a Downloads room with pause, resume, retry, cancel, play, refresh, and reveal actions; completed media is never deleted implicitly.
- Added device-global local-library roots with recursive scanning and filesystem watching, filename/NFO movie and episode parsing, lightweight fingerprints, move/duplicate detection, external subtitle discovery, repair tools, and direct libmpv playback.

### Customization, backup, and operations

- Added versioned native theme and player-layout manifests with Side Rail, Top Bar, Minimal, and Classic presets, validated fonts/images, managed profile assets, mandatory player controls, safe import/export, and reset paths.
- Added logical backup and restore with manifest validation, restore preview, a safety backup before apply, default secret exclusion, and optional Argon2id/XChaCha20-Poly1305 encrypted secret export.
- Added vault-backed webhook and Telegram notification settings, regional and bandwidth controls, an opt-in connection speed test, and a redacted local diagnostic ZIP with a prefilled issue link.
- Added native profile, integrations, operations, hotkey-editor, Downloads, and local-library Slint surfaces while preserving the existing Stremio visual system.



## 1.0.4 - 2026-07-25

### Downloads
- **Windows**: [Installer](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/StremioSetup-v1.0.4-x64.exe) | [Updater package](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/stremio-native-v1.0.4-x86_64-pc-windows-msvc.zip)
- **Linux**: [Binary](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/stremio-native-v1.0.4-x86_64-unknown-linux-gnu)
- **Debian / Ubuntu**: [DEB Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/stremio-native_1.0.4-1_amd64.deb)
- **Arch Linux**: [Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/stremio-native-1.0.4-1-x86_64.pkg.tar.zst)
- **Fedora**: [RPM Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.4/stremio-native-1.0.4-1.fc44.x86_64.rpm)

### Reliable Windows self-updates
- Stages the downloaded installer first, hands it to the outer application lifecycle, and launches it only after the UI, playback engine, tray, and stream server have shut down.
- Enables Inno Setup logging and a force-close fallback for older clients that launch Setup before their shutdown completes.
- Moves fresh native installations to `%LOCALAPPDATA%\Programs\stremio-native`, avoiding collisions with the official Stremio installation while preserving the registered directory for upgrades.

### Native operating-system media controls
- Adds SMTC on Windows, MPRIS on Linux, and MediaRemote integration on macOS for metadata, playback status, play/pause, seeking, stop, and next-episode commands.
- Adds a Windows taskbar thumbnail play/pause control and taskbar playback progress, with a stable AppUserModelID for correct application naming and icon resolution.
- Holds an operating-system sleep inhibitor only while video is playing and releases it on pause, stop, player close, or process shutdown.

## 1.0.3 - 2026-07-24

### Browser-style smooth scrolling
- Retuned Slint's scroll physics to browser values across every scroll surface: a 100px wheel notch (was 60px), a 250ms cubic ease-out per notch (was a 180ms quadratic step), and a 1200px/s² fling deceleration (was 2000px/s²).
- Added a cubic ease-out simulation matching the Chromium impulse response, integrated incrementally so it composes with `ListView`'s mid-animation viewport corrections instead of fighting them.
- Kept touchpad gestures tracking the fingers 1:1 by applying the notch scale only to phaseless wheel steps.
- These live in `vendor/i-slint-core`; see `vendor/i-slint-core/PATCHES.md`.

### Runtime performance and responsiveness
- Reused Turso connections and in-process Axum routers, applied connection PRAGMAs once, and moved log retention work off the write path.
- Removed the fixed 4ms state-projection delay, reused Slint stream models, and reduced image decode allocations and disk-cache syscalls.
- Shared MPV track state across high-frequency updates, parsed track metadata in one pass, rendered video before Slint composition, and moved shader filesystem preparation off the UI thread.
- Shortened the stream-row highlight transition and stopped the player buffering timer when playback is idle.

### Maintenance and playback polish
- Updated the Rust dependency set, including Turso, Tokio, mlua, zip, and arboard.
- Restored player shortcut focus after automatic file transitions and improved native pointer visibility recovery.

## 1.0.2 - 2026-07-22

### Downloads
- **Windows**: [Installer](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/StremioSetup-v1.0.2-x64.exe) | [Portable](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/stremio-native-v1.0.2-x86_64-pc-windows-msvc.zip)
- **Linux**: [Binary](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/stremio-native-v1.0.2-x86_64-unknown-linux-gnu)
- **Debian / Ubuntu**: [DEB Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/stremio-native_1.0.2_amd64.deb)
- **Arch Linux**: [Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/stremio-native-1.0.2-1-x86_64.pkg.tar.zst)
- **Fedora**: [RPM Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.2/stremio-native-1.0.2-1.x86_64.rpm)

### Skia rendering and video upscalers
- Replaced the forced FemtoVG/GLES path with Slint's Skia OpenGL renderer and explicit native OpenGL context selection.
- Added typed OpenGL diagnostics and capability gating so Anime4K and FSR are enabled only on desktop OpenGL 3.3 or newer while ordinary playback remains available on older or embedded contexts.
- Made MPV shader configuration atomic, preserved Skia's OpenGL state across MPV callbacks, and exposed acknowledged shader availability and status throughout the player and onboarding UI.
- Added all six Anime4K modes plus AMD FSR with persistent preferences, download/readiness coordination, rejection handling, and safe context recreation.

### Native timeline thumbnail previews
- Replaced the process-per-hover thumbnail draft with a persistent secondary libmpv worker that requires no standalone `mpv.exe`, IPC socket, temporary image, or PNG decoder.
- Added prewarming, coalesced keyframe seeks, delayed exact refinement, stale-request protection, rotation handling, tightly packed RGBA readback, and a bounded 16 MiB exact-frame cache.
- Added aspect-preserving seekbar presentation, loading and timestamp states, immediate settings control, legacy preference migration, and graceful fallback for live, non-seekable, and audio-only sources.
- Added ThumbFast attribution and the referenced MPL 2.0 source notice.

### Onboarding and interface fixes
- Added the native onboarding flow and playback setup page, including upscaler capability status, hardware acceleration, seek duration, subtitle preferences, release highlights, and onboarding audio.
- Corrected renderer-dependent layout and hit testing across onboarding, media carousels, overlays, sliders, board cards, player controls, and settings.
- Reduced redundant image projections and strengthened stale UI update rejection during asynchronous navigation and playback changes.

### Windows build and packaging
- Kept release binaries at the x86-64-v3 baseline while linking native vcpkg libraries statically against the dynamic MSVC CRT expected by rust-skia.
- Added app-local VC143 runtime staging, dependency verification with `dumpbin`, and a SHA-256 runtime manifest so installer users do not need a separate redistributable installation.
- Increased MSVC PDB page size for the large stream-server debug DLL, preventing nondeterministic `LNK1318: LIMIT (12)` failures without discarding debug symbols.
- Updated GitHub Actions triplets, caches, artifact staging, and installer inputs for the static-library/dynamic-CRT configuration.

## 1.0.1 - 2026-07-19

### Downloads
- **Windows**: [Installer](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/StremioSetup-v1.0.1-x64.exe) | [Portable](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/stremio-native-v1.0.1-x86_64-pc-windows-msvc.zip)
- **Linux**: [Binary](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/stremio-native-v1.0.1-x86_64-unknown-linux-gnu)
- **Debian / Ubuntu**: [DEB Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/stremio-native_1.0.1_amd64.deb)
- **Arch Linux**: [Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/stremio-native-1.0.1-1-x86_64.pkg.tar.zst)
- **Fedora**: [RPM Package](https://github.com/perpetus/stremio-native/releases/download/v1.0.1/stremio-native-1.0.1-1.x86_64.rpm)

### Packaging and Distribution
- Added **Flatpak** infrastructure including desktop entry, appstream metainfo, and a sandboxed Boost compilation module.
- Added **Debian (`.deb`)** package generation.
- Added **Arch Linux (`.pkg.tar.zst`)** package generation using `makepkg` (optimized to reuse the precompiled Linux binary).
- Added **Fedora (`.rpm`)** package generation using `rpmbuild`.

### Lazy Loading and UI Polish
- Integrated a lazy-loaded plugin system.
- Optimized catalog updates in `board.rs` and `search.rs` to use in-place updates, preventing scroll-snapping in ListView during lazy loading.
- Bumped application version to `1.0.1`.

## 1.0.0 - 2026-07-18

### Desktop lifecycle and startup

- Projects the persisted model for the active tab synchronously before starting network loads and performs tab-entry projection on Slint's UI thread, preventing an older queued snapshot from replacing newer Continue Watching, Calendar, Library, Discover, Addons, or Settings state.
- Runs Core sequential effects through a single FIFO executor instead of spawning them concurrently, so an older library/profile storage snapshot cannot commit after a newer snapshot and reappear after restart.
- Reloads only the bounded initial Board/Search catalog range when first-login profile hydration introduces addon catalogs that Core intentionally leaves unloaded, removing the former full-restart requirement.
- Invalidates Calendar's cached metadata requests only when its relevant library items or addon catalogs change; unchanged revisits reuse the ready schedule without a network reload.
- Uses Core's canonical storage-key constants at startup, retains a legacy `server_urls` read fallback, and maps the legacy JSON filename to the canonical `streaming_server_urls` database key.
- Shows the Slint client and starts its event loop before icon lookup, tray/update setup, database initialization, stream-server startup, storage hydration, Core construction, or MPV initialization; the responsive loading UI is now the first startup milestone and reports `shell_ready_ms` for cold-start profiling.
- Runs stream-server startup and all independent Core storage reads concurrently after configuration is available.
- Configures Turso WAL through its row-returning query path, batches the remaining pragmas and schema work, migrates legacy storage in one transaction, and defers log/image-table maintenance beyond the first-frame window.
- Initializes libmpv's shared OpenGL context from the first available render callback after deferred engine startup and requests that callback explicitly, fixing audio-only playback when Slint's one-time graphics-setup event occurred before MPV was ready.
- Queues network-backed external subtitles through libmpv's asynchronous command API and cancels outstanding subtitle requests before Stop, keeping the MPV actor free to process Player Back immediately while preserving ordered `loadfile`/`stop` semantics.
- Reprojects a matching ready Core details model immediately on every details entry path, preventing repeat visits to cached titles from waiting forever for a state event Core correctly omits.
- Keeps details-page Back navigation available during genuine metadata loading so a failed or slow request cannot trap the client on its skeleton state.
- Removes the tray component by ownership during post-event-loop shutdown instead of changing its finalized visibility property, preventing Slint's `Constant property being changed` panic on quit.
- Adds a native system tray with GUI-relevant actions for opening Stremio, Settings, logs, update checks, installation, and quit; closing the window now respects the quit-on-close setting and otherwise hides to the tray.
- Queues tray-driven show/navigation operations onto Slint's event loop to avoid re-entrant Winit window borrows.
- Adds single-instance activation plus official `stremio:` and `magnet:` deep-link forwarding, with commands queued until Core and playback are ready.
- Keeps the latest Discord activity pending while IPC is unavailable, retries connection with a bounded 2-to-30-second backoff, and treats media/pause/resume activity changes as reconnect opportunities without blocking the UI.

### Native shell and UI polish

- Uses the official desktop card interaction split: one Discover click selects and loads the metadata preview, a double-click opens full details, and Library retains its one-click details route through the same shared card primitive.
- Uses the stream-server's exact `icon_48.png` and `app.ico` assets for the tray, Slint window, taskbar, executable resources, and Windows installer.
- Applies the official shell's `#15122b` Windows caption color with white caption text while keeping the operating system's native title-bar controls.
- Centers the Stremio navigation mark against the same fixed rail and header tokens used by the sidebar icons at every responsive UI scale.
- Vertically centers the details stream-row play button in a full-height action slot, including rows whose descriptions wrap.
- Adds localized tray/update strings, a web-style language selector, application/build/shell versions in their official Settings positions, and shell version `1.0.0`.
- Adds an official-style update notification and installer flow backed by GitHub releases through `self_update`.

### Playback dependency and release system

- Replaces the tracked static MPV SDK with the pinned optimized x86-64-v3 `libmpv-2.dll` and COFF import library from the trusted shinchiro GitHub release.
- Compiles Windows and Linux x64 Rust release code for the reproducible `x86-64-v3` CPU baseline, while the local Windows vcpkg graph uses a distinct `x64-windows-v4-static-release` triplet with `/arch:AVX512`. The separation prevents v3/v4 cache reuse and avoids runner-specific `target-cpu=native` output.
- Downloads, extracts, SHA-256 verifies, caches, links, and deploys the DLL and pinned licenses directly from the Rust build script; Cargo builds no longer require PowerShell, 7-Zip, or repository-stored media binaries.
- Resolves dynamic libmpv through `pkg-config` on Linux, with `STREMIO_MPV_DIR` retained as an explicit local SDK override.
- Pins the current Core head plus its `flate2` compatibility correction from `perpetus/stremio-core`, and pins the lifecycle-fixed stream-server revision through remote Git dependencies, so clean CI checkouts do not rely on sibling repositories.
- Disables stream-server's standalone Windows EXE resource table only when it is embedded, preventing duplicate `VERSIONINFO`/icon resources while preserving the GUI executable's own `1.0.0` metadata.
- Preserves only OpenGL state supported by the active context and uses an ES2-compatible RGBA render target, preventing ES3-only libmpv sharing operations from leaking `GL_INVALID_ENUM` into Slint/FemtoVG on Windows.
- Adds clean Windows and Linux release jobs. The Windows job also produces the Inno Setup installer and GitHub updater archive.
- Provisions the optimized static libtorrent 2.0.13 dependency on clean Windows runners through stream-server's pinned vcpkg baseline, overlay, triplet, and GitHub Actions cache.
- Publishes tagged `v*` builds automatically after both platforms pass, with updater-compatible assets, the Linux binary, SHA-256 checksums, direct download links, the matching detailed changelog section, categorized commit links, and a full comparison link.

### Resource baseline

- The settled `1.0.0` process measured 358.6 MB private working set and 0.19% five-second CPU, 455.8 MB (56.0%) below the retained 814.4 MB official Stremio WebView2 baseline.

## Earlier implementation baseline - 2026-07-16

### Highlights

- Reworked the desktop shell and all primary pages around a reusable Slint component system aligned with the official Stremio interaction model.
- Restored end-to-end libmpv playback with direct OpenGL texture composition, full player controls, deterministic first-frame handling, and event coalescing.
- Added typed navigation, global search, Discord Rich Presence, TheIntroDB skip segments, centralized Turso storage, and Windows media-key handling.
- Reduced retained image memory and redundant model/UI work; the latest settled native build measured 406.7 MB in Task Manager versus the retained 814.4 MB official Stremio baseline.

### Application shell and navigation

- Added a typed `NavigationController` with explicit routes for tabs, search, metadata details, addon details, and the player.
- Added back and forward history, route revisions, discover-preview selection, and stale-request rejection so late asynchronous responses cannot overwrite newer navigation.
- Centralized projection of active tab, details, addon dialog, and player visibility into `MainWindow`.
- Reworked the sidebar and top navigation with official Stremio assets, expandable labels, search, profile controls, and window actions.
- Added global keyboard shortcuts plus Windows media-key handling for play, pause, and next episode.
- Added pause-on-occlusion behavior when the corresponding player preference is enabled.

### Slint UI and design system

- Expanded the theme from a small palette into semantic tokens for backgrounds, modal and drawer surfaces, controls, overlays, dividers, scrims, status colors, focus, title bar, muted text, and skeleton states.
- Added reusable action groups, buttons, checkboxes, radio buttons, number and color inputs, text/search inputs, selects, sliders, overlays, horizontal navigation and scrolling, shortcuts, transitions, fallbacks, feedback states, loading placeholders, media carousels, metadata rows, metadata previews, and share prompts.
- Rebuilt Board, Discover, Library, Calendar, Addons, Details, Search, Auth, Settings, and Player pages to use the shared component system.
- Added loading, empty, error, placeholder, context-menu, modal, bottom-sheet, and drawer states across the main routes.
- Added Continue Watching projection alongside board catalogs without hiding it during catalog refreshes.
- Added Discover split-preview navigation, metadata actions, genre/catalog filters, and grid presentation.
- Added global search suggestions and a dedicated results route.
- Added addon source/type filters, installed/community grouping, add-addon flow, details, configuration state, and install/uninstall actions.
- Added calendar item projection and isolated calendar navigation into metadata details.

### Playback and libmpv

- Reconnected Stremio Core stream selection to the statically linked libmpv runtime and Slint's shared OpenGL render path.
- Passes resume position directly through MPV's per-file `start=` option, removing the delayed second exact seek after `file-loaded`.
- Distinguishes render-context initialization from a real decoded frame and reveals video only after the first actual MPV render update.
- Keeps cache buffering separate from initial loading so decoded video is not covered by artwork during later buffering.
- Corrected Windows borrowed-texture orientation with `MPV_RENDER_PARAM_FLIP_Y = 0` and retained aspect-preserving presentation.
- Added a coalescing playback-event inbox that replaces adjacent high-frequency state snapshots without reordering control events.
- Added a UI projection cache and scheduler so only changed playback properties are sent to Slint and at most one state update is queued at a time.
- Added playback, pause, seek, short-seek, volume, mute, fullscreen, speed, audio-track, subtitle-track, subtitle-language, episode, scale, and stream callbacks.
- Added buffered progress, playback statistics, track metadata, stream metadata, player error state, episode drawer, and auto-hiding controls.
- Added first-frame and load timing diagnostics for future playback profiling.
- Added tests for playback event coalescing and orderly inbox shutdown.

### Discord and skip segments

- Added an isolated Discord Rich Presence worker with connect, disconnect, set activity, clear activity, artwork, and playback timestamp support.
- Added configurable Discord activity projection from the current media and playback state.
- Added TheIntroDB v3 segment retrieval for intros, recaps, credits, and previews, with request timeouts and optional bearer authentication.
- Added configurable segment types and context-sensitive skip buttons in the player.
- Added boundary tests for active skip-segment selection.

### Storage and configuration

- Centralized application and Stremio Core storage on a shared Turso database installed through `core-env`.
- Added WAL, normal synchronous mode, memory temp storage, and a bounded SQLite page cache for the local database.
- Added `core_storage`, settings, and logs schemas plus batch setting reads/writes and log pruning.
- Added migration of legacy JSON storage buckets into Turso and migration of `config.json` into the database with a `.bak` handoff.
- Removed the obsolete database-backed image BLOB cache in favor of the bounded memory/filesystem image pipeline.
- Added versioned application configuration and migration of the generated legacy palette while preserving user-customized themes.
- Added configuration for TheIntroDB credentials and per-segment visibility.
- Merges both `library_recent` and `library` storage buckets during startup to preserve recent and long-term library state.

### Performance and resource use

- Registered MiMalloc as the global allocator.
- Reduced the base decoded-image cache from 256 MiB to 32 MiB and added a separate required-image working set with a 60-second idle expiry.
- Added bounded image-fetch workers with independent network, disk-read, and decode concurrency limits.
- Batches image refreshes onto the Slint event loop and safely rearms refresh delivery when new URLs arrive during a pending update.
- Added stable fingerprints for catalogs, profiles, details, calendar, search, addons, and stream lists to skip unchanged model projections.
- Patches cached images into existing Slint models rather than rebuilding entire page models for every image completion.
- Coalesces high-frequency MPV state and redraw work before it reaches the UI thread.
- Avoids rewriting generated icon fonts and Slint font imports when their contents have not changed.
- Loads independent storage buckets concurrently and keeps blocking stream-server startup off the asynchronous executor.
- Added scoped profiling modes for UI, I/O, playback, and full traces in debug builds.
- Compiles tracing out of release builds to minimize production profiling overhead.

### Reliability and diagnostics

- Added a synchronous panic-log fallback with captured backtraces for failures that occur before the non-blocking logger drains.
- Handles poisoned synchronization primitives through explicit recovery instead of panicking in the UI and playback bridges.
- Added navigation tests for invalid tabs, player/details back behavior, rapid metadata navigation, search history, forward history, and addon-route scoping.
- Added configuration migration tests and image-cache budget tests.
- Preserves the Windows GUI subsystem in release builds so launching the application does not open a console window.

### Dependencies and build

- Added `discord-rich-presence`, MiMalloc, and the Slint Winit 0.30 integration required for native media-key events.
- Uses the workspace Turso dependency with default features disabled, reducing the dependency graph and avoiding unwanted default integrations.
- Updated `Cargo.lock` to the dependency closure used by the current successful release build.
- Release build command: `cargo build --release --package stremio-native`.

### Known limitations

- The bundled static libmpv SDK and `playback-mpv/build.rs` currently support only `x86_64-pc-windows-msvc`.
- UI parity work still benefits from manual visual validation at multiple window sizes and DPI scales.
- Playback, subtitle/audio menu behavior, and real streaming should be smoke-tested with live media after each renderer or player change.
- The player buffering pulse timer is not yet gated by player-page visibility; the measured minimized CPU use is low, but a dedicated redraw trace is still recommended.
- Standalone Slint preview files, runtime preview JSON, and captured QA screenshots are development artifacts and are intentionally not part of the release-build commit.
