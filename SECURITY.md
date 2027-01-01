# Security Policy

## Reporting a vulnerability

Please report security issues privately to the maintainer listed in the repository
profile instead of opening a public issue. Include reproduction steps and the
affected version; avoid attaching real account credentials, session tokens, or
private library data.

## Credential and local-data model

- **Stremio session tokens** are stored in the operating system credential store
  (Windows Credential Manager, macOS Keychain, or Secret Service on Linux). The
  local SQLite rows contain only a sentinel (`__STREMIO_NATIVE_OS_VAULT__`).
  Plaintext tokens from older builds are migrated to the vault for every local
  profile at startup. Logging out or switching to a signed-out profile removes
  the stored token from the vault.
- **Integrations and provider/debrid keys** are also held in the OS credential
  store, scoped per local profile. This includes the **SubDL API key** used by
  RustySubs (`provider/<profile>/subdl`); it is validated before being stored and
  is never written to configuration, logs, diagnostic archives, or subtitle files.
  Provider keys are never written to `profile_integrations` metadata.
- **Login forms** mask password fields, clear passwords from UI state immediately
  after submission, and do not write email/password to logs or disk.
- **Backups** exclude secrets by default. When secrets are explicitly included,
  the `secrets.enc` block is encrypted with XChaCha20-Poly1305 using a key derived
  with Argon2id from a passphrase of at least 12 characters. PIN hashes and any
  legacy plaintext Stremio auth keys are redacted from `database.json`.
  User-requested backup ZIPs live under `backups/` and remain controlled by backup
  settings; automatic cleanup of internal plaintext database snapshots never
  removes them.
  The `database.json` payload inside a user-requested backup ZIP is plaintext
  JSON (tokens and PIN hashes are redacted, and secrets are only added as an
  encrypted `secrets.enc` block when explicitly enabled with a passphrase).
  Store backup archives in a protected location or encrypted volume.
  If a restore fails before the atomic swap (for example because the replacement
  file cannot be moved over the live database), the app reopens the unchanged live
  database and reactivates core storage so the session remains usable without a
  restart; a failed reopen is logged and requires a restart.
- **Local database encryption:** The local Turso database is encrypted at rest by
  default with Turso page-level encryption (AEGIS-256) using a random 256-bit key
  stored in the OS credential store (`database/encryption-key`). Existing
  plaintext databases are migrated once through a validated encrypted rebuild.
  Temporary migration safety copies and legacy internal plaintext snapshots under
  `database-backups/` are removed after successful encryption.
- **Encryption fallback and key loss:** If the OS vault is unavailable or the
  plaintext migration fails, the app logs a warning and falls back to the working
  plaintext database instead of blocking startup (a later startup retries
  encryption once the vault works). Once the database is encrypted, a missing or
  unavailable vault key is fatal: the app refuses to open the encrypted database
  rather than generating a replacement key or discarding data.
- **Diagnostics** redact credential-bearing headers, query parameters, and
  key/value tokens (including `authorization`, `x-stremio-token`, cookies,
  sessions, passwords, and API keys) before archiving local logs.
- **Local data location:** `%LOCALAPPDATA%\RustyStremio` on Windows or the
  platform data directory on macOS/Linux. Data from the legacy
  `%LOCALAPPDATA%\stremio-native` directory is migrated automatically into the new
  location, and existing OS-vault credentials remain compatible. On Unix the
  directory tree is restricted to the owner (`0700`) and data/log files to `0600`.
  On Windows the app applies a protected owner-only DACL (current user and SYSTEM)
  to its data directories and sensitive database/log files, including portable
  mode and `RUSTYSTREMIO_DATA_DIR` (the legacy `STREMIO_DATA_DIR` alias is also
  supported).
- **External URLs** opened in the system browser are restricted to `http` and
  `https` schemes.
- **No analytics pipeline:** the Stremio Core `analytics` Cargo feature is disabled
  at build time, so its event collection/upload module is not compiled into the
  desktop binary. The desktop environment's analytics flush and context hooks are
  no-ops and return no data. RustyStremio does not operate a telemetry endpoint.
- **Streaming-server authentication:** the desktop app generates a fresh 256-bit
  per-run token, binds the embedded server to loopback, and sends the token only to
  protected loopback routes. Standalone server runs generate and persist a 256-bit
  token in the config directory (`auth-token`, owner-only permissions on Unix) and
  require `X-Stremio-Token` on protected routes; LAN exposure requires a configured
  token, and token initialization failure aborts startup.
- **Signed updates:** release artifacts are listed in `SHA256SUMS.txt` and signed
  with Ed25519 (`SHA256SUMS.txt.sig`). The release workflow fails early on tagged
  builds when the signing secret/public key are missing or do not match, and release
  builds refuse auto-updates when no public key was compiled in or signature
  verification fails.

The database encryption key is protected by the operating system credential
vault and the database files remain additionally protected by owner-only
permissions. The OS credential vault must be available for startup once the
database has been encrypted. Use full-disk encryption if local physical access,
swap files, or OS-level copies are part of your threat model, and remember that
the vault key itself is only as protected as the logged-in OS account.
