use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::{Component, Path},
};

use argon2::Argon2;
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const BACKUP_VERSION: u32 = 1;
const MAX_BACKUP_DATABASE_BYTES: usize = 128 * 1024 * 1024;
const AUTH_VAULT_SENTINEL: &str = "__STREMIO_NATIVE_OS_VAULT__";
const EXPORT_TABLES: [&str; 8] = [
    "local_profiles",
    "app_state",
    "profile_settings",
    "profile_core_storage",
    "profile_integrations",
    "download_jobs",
    "local_roots",
    "local_media_items",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BackupManifestV1 {
    pub version: u32,
    pub application_version: String,
    pub created_at: i64,
    pub includes_secrets: bool,
    pub payload_checksum: String,
    pub table_rows: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct DatabasePayload {
    tables: BTreeMap<String, Vec<Vec<serde_json::Value>>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RestorePreview {
    pub manifest: BackupManifestV1,
    pub profile_count: usize,
    pub download_count: usize,
    pub local_media_count: usize,
}

#[derive(Deserialize, Serialize)]
pub struct SecretExportEntry {
    pub credential_ref: String,
    pub kind: credential_store::SecretKind,
    pub value: Vec<u8>,
}

pub struct SecretExport {
    pub passphrase: String,
    pub entries: Vec<SecretExportEntry>,
}

impl Drop for SecretExport {
    fn drop(&mut self) {
        self.passphrase.zeroize();
        for entry in &mut self.entries {
            entry.value.zeroize();
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum BackupError {
    #[error("backup database operation failed")]
    Database,
    #[error("backup file operation failed")]
    Filesystem,
    #[error("backup archive is invalid")]
    InvalidArchive,
    #[error("backup database payload exceeds the size limit")]
    TooLarge,
    #[error("backup schema version is unsupported")]
    UnsupportedVersion,
    #[error("backup integrity validation failed")]
    Integrity,
    #[error("secret export passphrase is too short")]
    WeakPassphrase,
    #[error("secret encryption operation failed")]
    Encryption,
    #[error("backup worker stopped unexpectedly")]
    WorkerStopped,
}

pub async fn create_backup(
    destination: &Path,
    secrets: Option<SecretExport>,
) -> Result<BackupManifestV1, BackupError> {
    let mut payload = export_database().await?;
    // Never write Argon2 PIN hashes or Stremio session tokens into plaintext
    // `database.json` inside the ZIP. Session tokens stay in the OS vault (or
    // the separately encrypted `secrets.enc` block when explicitly requested).
    redact_pin_hashes(&mut payload);
    redact_core_auth_keys(&mut payload);
    let table_rows = payload
        .tables
        .iter()
        .map(|(table, rows)| (table.clone(), rows.len()))
        .collect();
    let includes_secrets = secrets.is_some();
    let encrypted_secrets = secrets.map(encrypt_secrets).transpose()?;
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|_| BackupError::Filesystem)?;
        }
        // Predictable temp paths can be pre-created/symlinked by another local
        // process. Reserve a fresh unique file with exclusive creation.
        let temp_name = format!(
            ".{}.{}.tmp",
            destination
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("backup"),
            uuid::Uuid::new_v4()
        );
        let temporary = destination.with_file_name(temp_name);
        let mut open_options = std::fs::OpenOptions::new();
        open_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_options.mode(0o600);
        }
        let file = open_options
            .open(&temporary)
            .map_err(|_| BackupError::Filesystem)?;
        let mut archive = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o600);
        let write_result = (|| -> Result<BackupManifestV1, BackupError> {
            // Stream database.json through the deflater and hasher instead of
            // materializing a second full JSON copy in memory.
            archive
                .start_file("database.json", options)
                .map_err(|_| BackupError::Filesystem)?;
            let mut writer = HashingWriter::new(&mut archive, MAX_BACKUP_DATABASE_BYTES as u64);
            let serialized = serde_json::to_writer(&mut writer, &payload);
            let exceeded = writer.exceeded;
            let checksum = writer.checksum();
            drop(writer);
            if exceeded {
                return Err(BackupError::TooLarge);
            }
            serialized.map_err(|_| BackupError::Filesystem)?;
            drop(payload);

            let manifest = BackupManifestV1 {
                version: BACKUP_VERSION,
                application_version: env!("CARGO_PKG_VERSION").to_owned(),
                created_at: chrono::Utc::now().timestamp(),
                includes_secrets,
                payload_checksum: checksum,
                table_rows,
            };
            let manifest_json =
                serde_json::to_vec_pretty(&manifest).map_err(|_| BackupError::InvalidArchive)?;
            write_archive_file(&mut archive, "manifest.json", &manifest_json, options)?;
            if let Some(encrypted_secrets) = encrypted_secrets {
                write_archive_file(&mut archive, "secrets.enc", &encrypted_secrets, options)?;
            }
            archive.finish().map_err(|_| BackupError::Filesystem)?;
            Ok(manifest)
        })();
        let manifest = match write_result {
            Ok(manifest) => manifest,
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
        };
        if std::fs::rename(&temporary, &destination).is_err() {
            let _ = std::fs::remove_file(&temporary);
            return Err(BackupError::Filesystem);
        }
        Ok(manifest)
    })
    .await
    .map_err(|_| BackupError::Filesystem)?
}

pub async fn preview_restore(path: &Path) -> Result<RestorePreview, BackupError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (manifest, payload) = read_and_validate(&path)?;
        Ok(preview(manifest, &payload))
    })
    .await
    .map_err(|_| BackupError::WorkerStopped)?
}

pub async fn restore(path: &Path, expected_checksum: &str) -> Result<RestorePreview, BackupError> {
    let path = path.to_path_buf();
    let expected_checksum = expected_checksum.to_owned();
    let (manifest, mut payload) = tokio::task::spawn_blocking(move || {
        let (manifest, payload) = read_and_validate(&path)?;
        verify_expected_checksum(&manifest, &expected_checksum)?;
        Ok((manifest, payload))
    })
    .await
    .map_err(|_| BackupError::WorkerStopped)??;
    let result_preview = preview(manifest, &payload);
    redact_core_auth_keys(&mut payload);
    sanitize_restored_download_jobs(&mut payload)?;
    let mut conn = crate::db::get_conn()
        .await
        .map_err(|_| BackupError::Database)?;
    let transaction = conn
        .transaction()
        .await
        .map_err(|_| BackupError::Database)?;
    for table in EXPORT_TABLES.iter().rev() {
        transaction
            .execute(&format!("DELETE FROM {table}"), ())
            .await
            .map_err(|_| BackupError::Database)?;
    }
    for table in EXPORT_TABLES {
        let rows = payload.tables.remove(table).unwrap_or_default();
        restore_table(&transaction, table, rows).await?;
    }
    transaction
        .commit()
        .await
        .map_err(|_| BackupError::Database)?;
    Ok(result_preview)
}

fn verify_expected_checksum(
    manifest: &BackupManifestV1,
    expected_checksum: &str,
) -> Result<(), BackupError> {
    if manifest.payload_checksum == expected_checksum {
        Ok(())
    } else {
        Err(BackupError::Integrity)
    }
}

pub fn decrypt_secret_payload(
    encrypted: &[u8],
    passphrase: &str,
) -> Result<Vec<SecretExportEntry>, BackupError> {
    if encrypted.len() < 44 || &encrypted[..4] != b"SNV1" {
        return Err(BackupError::InvalidArchive);
    }
    let salt = &encrypted[4..20];
    let nonce = <&XNonce>::try_from(&encrypted[20..44]).map_err(|_| BackupError::InvalidArchive)?;
    let ciphertext = &encrypted[44..];
    let mut key = derive_key(passphrase, salt)?;
    let cipher = XChaCha20Poly1305::new((&key).into());
    let decrypted = cipher.decrypt(nonce, ciphertext);
    key.zeroize();
    let mut plaintext = decrypted.map_err(|_| BackupError::Encryption)?;
    let result = serde_json::from_slice(&plaintext).map_err(|_| BackupError::InvalidArchive);
    plaintext.zeroize();
    result
}

pub async fn read_secret_export(
    path: &Path,
    passphrase: &str,
) -> Result<Vec<SecretExportEntry>, BackupError> {
    let path = path.to_path_buf();
    let mut passphrase = passphrase.to_owned();
    tokio::task::spawn_blocking(move || {
        let result = read_secret_export_blocking(&path, &passphrase);
        passphrase.zeroize();
        result
    })
    .await
    .map_err(|_| BackupError::WorkerStopped)?
}

fn read_secret_export_blocking(
    path: &Path,
    passphrase: &str,
) -> Result<Vec<SecretExportEntry>, BackupError> {
    const MAX_SECRETS_BYTES: u64 = 8 * 1024 * 1024;
    let file = File::open(path).map_err(|_| BackupError::Filesystem)?;
    let mut archive = ZipArchive::new(file).map_err(|_| BackupError::InvalidArchive)?;
    let mut encrypted = Vec::new();
    archive
        .by_name("secrets.enc")
        .map_err(|_| BackupError::InvalidArchive)?
        .take(MAX_SECRETS_BYTES + 1)
        .read_to_end(&mut encrypted)
        .map_err(|_| BackupError::Filesystem)?;
    if encrypted.len() as u64 > MAX_SECRETS_BYTES {
        return Err(BackupError::InvalidArchive);
    }
    decrypt_secret_payload(&encrypted, passphrase)
}

async fn export_database() -> Result<DatabasePayload, BackupError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut tables = BTreeMap::new();
    for table in EXPORT_TABLES {
        let columns = table_columns(table);
        let sql = format!("SELECT {} FROM {table}", columns.join(", "));
        let mut cursor = conn
            .query(&sql, ())
            .await
            .map_err(|_| BackupError::Database)?;
        let mut rows = Vec::new();
        while let Some(row) = cursor.next().await.map_err(|_| BackupError::Database)? {
            rows.push(
                (0..columns.len())
                    .map(|index| sql_value(&row, index))
                    .collect(),
            );
        }
        tables.insert(table.to_owned(), rows);
    }
    Ok(DatabasePayload { tables })
}

fn sql_value(row: &turso::Row, index: usize) -> serde_json::Value {
    if let Ok(value) = row.get::<String>(index) {
        serde_json::Value::String(value)
    } else if let Ok(value) = row.get::<i64>(index) {
        serde_json::Value::Number(value.into())
    } else if let Ok(value) = row.get::<f64>(index) {
        serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::Value::Null
    }
}

fn redact_pin_hashes(payload: &mut DatabasePayload) {
    let Some(pin_idx) = table_columns("local_profiles")
        .iter()
        .position(|col| *col == "pin_hash")
    else {
        return;
    };
    if let Some(rows) = payload.tables.get_mut("local_profiles") {
        for row in rows {
            if let Some(cell) = row.get_mut(pin_idx) {
                *cell = serde_json::Value::Null;
            }
        }
    }
}

/// Replaces any legacy plaintext Stremio session key inside exported
/// `profile_core_storage.profile` rows with the OS-vault sentinel. The actual
/// token is never placed in the backup database payload.
fn redact_core_auth_keys(payload: &mut DatabasePayload) {
    let columns = table_columns("profile_core_storage");
    let Some(key_idx) = columns.iter().position(|col| *col == "key") else {
        return;
    };
    let Some(value_idx) = columns.iter().position(|col| *col == "value") else {
        return;
    };
    let Some(rows) = payload.tables.get_mut("profile_core_storage") else {
        return;
    };
    for row in rows {
        if row.get(key_idx).and_then(|cell| cell.as_str()) != Some("profile") {
            continue;
        }
        let Some(serde_json::Value::String(raw)) = row.get(value_idx) else {
            continue;
        };
        let Ok(mut profile) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        let Some(auth) = profile.get_mut("auth") else {
            continue;
        };
        let Some(auth_object) = auth.as_object_mut() else {
            continue;
        };
        let Some(key) = auth_object.get_mut("key") else {
            continue;
        };
        if key.is_null() || key.as_str() == Some(AUTH_VAULT_SENTINEL) {
            continue;
        }
        *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
        if let Ok(serialized) = serde_json::to_string(&profile)
            && let Some(cell) = row.get_mut(value_idx)
        {
            *cell = serde_json::Value::String(serialized);
        }
    }
}

fn download_destination_is_contained(destination: &Path) -> bool {
    if !destination.is_absolute()
        || destination
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let downloads_root = crate::paths::get().downloads();
    destination.starts_with(downloads_root) && destination != downloads_root
}

/// Restored download jobs are untrusted input: keep every file inside the
/// managed downloads directory and never auto-resume them. Users can review
/// and resume paused jobs explicitly after restoring.
fn sanitize_restored_download_jobs(payload: &mut DatabasePayload) -> Result<(), BackupError> {
    let columns = table_columns("download_jobs");
    let destination_idx = columns
        .iter()
        .position(|column| *column == "destination")
        .ok_or(BackupError::InvalidArchive)?;
    let state_idx = columns
        .iter()
        .position(|column| *column == "state")
        .ok_or(BackupError::InvalidArchive)?;
    let Some(rows) = payload.tables.get_mut("download_jobs") else {
        return Ok(());
    };
    for row in rows {
        let destination = row
            .get(destination_idx)
            .and_then(|cell| cell.as_str())
            .ok_or(BackupError::InvalidArchive)?;
        if !download_destination_is_contained(Path::new(destination)) {
            return Err(BackupError::InvalidArchive);
        }
        if let Some(state) = row.get_mut(state_idx) {
            *state = serde_json::Value::String("paused".to_owned());
        }
    }
    Ok(())
}

async fn restore_table(
    transaction: &turso::transaction::Transaction<'_>,
    table: &str,
    rows: Vec<Vec<serde_json::Value>>,
) -> Result<(), BackupError> {
    let columns = table_columns(table);
    let placeholders = std::iter::repeat_n("?", columns.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({placeholders})",
        columns.join(", ")
    );
    for row in rows {
        let values = row.into_iter().map(json_to_sql).collect::<Vec<_>>();
        transaction
            .execute(&sql, values)
            .await
            .map_err(|_| BackupError::Database)?;
    }
    Ok(())
}

fn json_to_sql(value: serde_json::Value) -> turso::Value {
    match value {
        serde_json::Value::Null => turso::Value::Null,
        serde_json::Value::Bool(value) => turso::Value::Integer(i64::from(value)),
        serde_json::Value::Number(value) => value
            .as_i64()
            .map(turso::Value::Integer)
            .or_else(|| value.as_f64().map(turso::Value::Real))
            .unwrap_or(turso::Value::Null),
        serde_json::Value::String(value) => turso::Value::Text(value),
        value => turso::Value::Text(value.to_string()),
    }
}

fn read_and_validate(path: &Path) -> Result<(BackupManifestV1, DatabasePayload), BackupError> {
    const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
    const MAX_DATABASE_BYTES: u64 = 128 * 1024 * 1024;
    let file = File::open(path).map_err(|_| BackupError::Filesystem)?;
    let mut archive = ZipArchive::new(file).map_err(|_| BackupError::InvalidArchive)?;
    let manifest: BackupManifestV1 = {
        let mut bytes = Vec::new();
        archive
            .by_name("manifest.json")
            .map_err(|_| BackupError::InvalidArchive)?
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| BackupError::Filesystem)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(BackupError::InvalidArchive);
        }
        serde_json::from_slice(&bytes).map_err(|_| BackupError::InvalidArchive)?
    };
    if manifest.version != BACKUP_VERSION {
        return Err(BackupError::UnsupportedVersion);
    }
    let (payload, checksum) = {
        let file = archive
            .by_name("database.json")
            .map_err(|_| BackupError::InvalidArchive)?;
        let mut reader = HashingReader::new(file.take(MAX_DATABASE_BYTES + 1));
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|_| BackupError::Filesystem)?;
        if bytes.len() as u64 > MAX_DATABASE_BYTES {
            return Err(BackupError::InvalidArchive);
        }
        let payload = serde_json::from_slice(&bytes).map_err(|_| BackupError::InvalidArchive)?;
        (payload, reader.finalize().to_hex().to_string())
    };
    if checksum != manifest.payload_checksum {
        return Err(BackupError::Integrity);
    }
    validate_payload(&payload)?;
    Ok((manifest, payload))
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
}

impl<R> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
        }
    }

    fn finalize(self) -> blake3::Hash {
        self.hasher.finalize()
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..read]);
        Ok(read)
    }
}

fn validate_payload(payload: &DatabasePayload) -> Result<(), BackupError> {
    if payload
        .tables
        .keys()
        .any(|table| !EXPORT_TABLES.contains(&table.as_str()))
    {
        return Err(BackupError::InvalidArchive);
    }
    for (table, rows) in &payload.tables {
        let expected = table_columns(table).len();
        if expected == 0 || rows.iter().any(|row| row.len() != expected) {
            return Err(BackupError::InvalidArchive);
        }
    }
    if let Some(pin_idx) = table_columns("local_profiles")
        .iter()
        .position(|col| *col == "pin_hash")
        && let Some(rows) = payload.tables.get("local_profiles")
        && rows
            .iter()
            .any(|row| row.get(pin_idx).is_some_and(|cell| !cell.is_null()))
    {
        return Err(BackupError::InvalidArchive);
    }
    Ok(())
}

fn preview(manifest: BackupManifestV1, payload: &DatabasePayload) -> RestorePreview {
    RestorePreview {
        profile_count: payload.tables.get("local_profiles").map_or(0, Vec::len),
        download_count: payload.tables.get("download_jobs").map_or(0, Vec::len),
        local_media_count: payload.tables.get("local_media_items").map_or(0, Vec::len),
        manifest,
    }
}

fn encrypt_secrets(mut export: SecretExport) -> Result<Vec<u8>, BackupError> {
    if export.passphrase.chars().count() < 12 {
        return Err(BackupError::WeakPassphrase);
    }
    let serialized = serde_json::to_vec(&export.entries);
    for entry in &mut export.entries {
        entry.value.zeroize();
    }
    let mut plaintext = serialized.map_err(|_| BackupError::Encryption)?;
    let mut salt = [0_u8; 16];
    let mut nonce = [0_u8; 24];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut nonce);
    let derived = derive_key(&export.passphrase, &salt);
    export.passphrase.zeroize();
    let mut key = match derived {
        Ok(key) => key,
        Err(error) => {
            plaintext.zeroize();
            return Err(error);
        }
    };
    let cipher = XChaCha20Poly1305::new((&key).into());
    let cipher_nonce = XNonce::from(nonce);
    let encrypted = cipher.encrypt(&cipher_nonce, plaintext.as_ref());
    plaintext.zeroize();
    key.zeroize();
    let ciphertext = encrypted.map_err(|_| BackupError::Encryption)?;
    let mut output = Vec::with_capacity(44 + ciphertext.len());
    output.extend_from_slice(b"SNV1");
    output.extend_from_slice(&salt);
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<[u8; 32], BackupError> {
    let mut key = [0_u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|_| BackupError::Encryption)?;
    Ok(key)
}

struct HashingWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
    written: u64,
    limit: u64,
    exceeded: bool,
}

impl<W> HashingWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            written: 0,
            limit,
            exceeded: false,
        }
    }

    fn checksum(&self) -> String {
        self.hasher.clone().finalize().to_hex().to_string()
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.written.saturating_add(buffer.len() as u64) > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::other("backup database exceeds size limit"));
        }
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        self.written = self.written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn write_archive_file(
    archive: &mut ZipWriter<File>,
    name: &str,
    bytes: &[u8],
    options: SimpleFileOptions,
) -> Result<(), BackupError> {
    archive
        .start_file(name, options)
        .map_err(|_| BackupError::Filesystem)?;
    archive
        .write_all(bytes)
        .map_err(|_| BackupError::Filesystem)
}

fn table_columns(table: &str) -> &'static [&'static str] {
    match table {
        "local_profiles" => &[
            "id",
            "name",
            "avatar",
            "role",
            "pin_hash",
            "created_at",
            "updated_at",
        ],
        "app_state" => &["key", "value"],
        "profile_settings" => &["profile_id", "key", "value"],
        "profile_core_storage" => &["profile_id", "key", "value"],
        "profile_integrations" => &[
            "profile_id",
            "provider",
            "enabled",
            "credential_ref",
            "metadata_json",
        ],
        "download_jobs" => &[
            "id",
            "profile_id",
            "title",
            "filename",
            "destination",
            "state",
            "source_kind",
            "credential_ref",
            "bytes_downloaded",
            "bytes_total",
            "error_code",
            "created_at",
            "updated_at",
            "completed_at",
        ],
        "local_roots" => &[
            "id",
            "path",
            "enabled",
            "recursive",
            "last_scan_at",
            "last_error",
        ],
        "local_media_items" => &[
            "id",
            "root_id",
            "path",
            "size_bytes",
            "modified_at",
            "fingerprint",
            "media_type",
            "title",
            "season",
            "episode",
            "metadata_json",
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_secret_export_passphrases_are_rejected() {
        assert_eq!(
            encrypt_secrets(SecretExport {
                passphrase: "short".to_owned(),
                entries: Vec::new(),
            }),
            Err(BackupError::WeakPassphrase)
        );
    }

    #[test]
    fn encrypted_secret_payload_round_trips_without_plaintext_leakage() {
        let encrypted = encrypt_secrets(SecretExport {
            passphrase: "correct horse battery staple".to_owned(),
            entries: vec![SecretExportEntry {
                credential_ref: "provider/test".to_owned(),
                kind: credential_store::SecretKind::ProviderApiKey,
                value: b"canary-secret".to_vec(),
            }],
        })
        .expect("encrypt");
        assert!(
            !encrypted
                .windows(13)
                .any(|window| window == b"canary-secret")
        );
        let decrypted =
            decrypt_secret_payload(&encrypted, "correct horse battery staple").expect("decrypt");
        assert_eq!(decrypted[0].value, b"canary-secret");
    }

    #[test]
    fn streaming_checksum_matches_the_original_json() {
        let source = br#"{"tables":{"app_state":[["key","value"]]}}"#;
        let mut reader = HashingReader::new(source.as_slice());
        let _: DatabasePayload = serde_json::from_reader(&mut reader).expect("payload");

        assert_eq!(reader.finalize(), blake3::hash(source));
    }

    #[test]
    fn restore_rejects_a_checksum_other_than_the_previewed_archive() {
        let manifest = BackupManifestV1 {
            version: BACKUP_VERSION,
            application_version: "test".to_owned(),
            created_at: 0,
            includes_secrets: false,
            payload_checksum: "confirmed".to_owned(),
            table_rows: BTreeMap::new(),
        };

        assert_eq!(
            verify_expected_checksum(&manifest, "replacement"),
            Err(BackupError::Integrity)
        );
    }

    #[test]
    fn backup_redacts_plaintext_stremio_auth_keys() {
        let mut payload = DatabasePayload {
            tables: BTreeMap::from([(
                "profile_core_storage".to_owned(),
                vec![
                    vec![
                        serde_json::Value::String("profile-1".to_owned()),
                        serde_json::Value::String("profile".to_owned()),
                        serde_json::Value::String(
                            serde_json::json!({
                                "auth": {
                                    "key": "super-secret-token",
                                    "user": {"email": "viewer@example.com"}
                                },
                                "settings": {}
                            })
                            .to_string(),
                        ),
                    ],
                    vec![
                        serde_json::Value::String("profile-1".to_owned()),
                        serde_json::Value::String("library".to_owned()),
                        serde_json::Value::String("{\"items\":[]}".to_owned()),
                    ],
                ],
            )]),
        };
        redact_core_auth_keys(&mut payload);
        let profile_row = &payload.tables["profile_core_storage"][0];
        let raw = profile_row[2].as_str().expect("row value");
        assert!(!raw.contains("super-secret-token"));
        let parsed: serde_json::Value = serde_json::from_str(raw).expect("json");
        assert_eq!(parsed["auth"]["key"], AUTH_VAULT_SENTINEL);
        assert_eq!(
            payload.tables["profile_core_storage"][1][2],
            serde_json::Value::String("{\"items\":[]}".to_owned())
        );
    }

    #[test]
    fn backup_redacts_pin_hashes_from_plaintext_payload() {
        let mut tables = BTreeMap::new();
        tables.insert(
            "local_profiles".to_owned(),
            vec![vec![
                serde_json::json!("profile-1"),
                serde_json::json!("Owner"),
                serde_json::Value::Null,
                serde_json::json!("owner"),
                serde_json::json!("$argon2id$v=19$m=19456,t=2,p=1$fakehash"),
                serde_json::json!(100),
                serde_json::json!(200),
            ]],
        );
        let mut payload = DatabasePayload { tables };
        redact_pin_hashes(&mut payload);
        let json = serde_json::to_string(&payload).expect("serialize");
        assert!(!json.contains("argon2"));
        assert_eq!(
            payload.tables["local_profiles"][0][4],
            serde_json::Value::Null
        );
        assert_eq!(
            payload.tables["local_profiles"][0][1],
            serde_json::json!("Owner")
        );
    }

    #[test]
    fn restored_download_jobs_must_stay_in_managed_directory_and_start_paused() {
        let downloads = crate::paths::get().downloads().to_path_buf();
        let inside = downloads.join("episode.mkv");
        let outside = downloads.join("..").join("outside.mkv");
        assert!(download_destination_is_contained(&inside));
        assert!(!download_destination_is_contained(&outside));
        let columns = table_columns("download_jobs").len();
        let mut row = vec![serde_json::Value::Null; columns];
        row[4] = serde_json::json!(inside.to_string_lossy());
        row[5] = serde_json::json!("downloading");
        let mut payload = DatabasePayload {
            tables: BTreeMap::from([("download_jobs".to_owned(), vec![row])]),
        };
        sanitize_restored_download_jobs(&mut payload).expect("valid destination");
        assert_eq!(payload.tables["download_jobs"][0][5], "paused");
        payload.tables.get_mut("download_jobs").unwrap()[0][4] =
            serde_json::json!(outside.to_string_lossy());
        assert_eq!(
            sanitize_restored_download_jobs(&mut payload),
            Err(BackupError::InvalidArchive)
        );
    }
}
