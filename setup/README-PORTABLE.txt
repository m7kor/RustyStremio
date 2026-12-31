RustyStremio - Portable Edition
=================================

This is the portable build of RustyStremio.

How to use:
1. Extract the entire folder to a writable location (USB drive, portable HDD, or any local folder).
2. Run `RustyStremio.exe`.
3. Keep all DLL files (`libmpv-2.dll`, `msvcp*.dll`, `vcruntime*.dll`) next to `RustyStremio.exe`.
4. All application data is stored in the `data` folder next to the executable:
   - `data/stremio.db` - local database (profiles, library cache, settings, downloads)
   - `data/logs/` - application logs and crash dumps
   - `data/cache/` - image and streaming caches
   - `data/streaming-server/` - embedded stream server configuration
   - `data/mpv/` - MPV configuration and captures
   - `data/plugins/` - Lua plugins
   - `data/downloads/` - downloads
   - `data/updates/` - staged updates (manual only)

Notes:
- Do not delete `portable.flag`; it tells the application to use the local `data` folder.
  If the flag is removed, the app falls back to `%LOCALAPPDATA%\RustyStremio` like the installed build.
- Everything stays inside this folder (no registry entries, no Start Menu shortcuts, no file associations).
- Secrets and login tokens still use the operating system credential vault
  (Windows Credential Manager) on this first portable release.
- Automatic background installation of updates is disabled in portable mode.
  To update, download the latest portable ZIP manually from:
  https://github.com/m7kor/RustyStremio/releases
- Keep the folder on a local NTFS disk while using torrent streaming; running from a slow
  removable drive may reduce playback caching performance.
- To move the portable installation to another PC, copy the whole folder including `data`.
