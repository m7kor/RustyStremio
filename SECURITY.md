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

The local SQLite database itself is not application-encrypted; it relies on the
operating system user account boundary and file permissions. Use full-disk
encryption if local physical access is part of your threat model.
