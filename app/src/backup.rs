use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use argon2::Argon2;
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
};
use rand::Rng;
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor},
};
use tokio::sync::mpsc;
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
        if let Some(parent) = destination.parent()
            && !parent.as_os_str().is_empty()
        {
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
        let (manifest, counts) = stream_archive_payload(&path, None, |_, _| Ok(()))?;
        Ok(preview_from_counts(manifest, &counts))
    })
    .await
    .map_err(|_| BackupError::WorkerStopped)?
}

pub async fn restore(path: &Path, expected_checksum: &str) -> Result<RestorePreview, BackupError> {
    let live_path = crate::paths::get().database().to_path_buf();
    let active_key = crate::db::active_database_encryption_key();
    let key_hex = active_key.as_deref().map(String::as_str);
    if key_hex.is_none()
        && crate::db::database_file_state(&live_path) == crate::db::DatabaseFileState::Encrypted
    {
        return Err(BackupError::Database);
    }
    let encrypted = key_hex.is_some();
    let expected_checksum = expected_checksum.to_owned();
    let prepared =
        prepare_restore_database_with_key(path, &expected_checksum, &live_path, key_hex).await?;
    let temp_path = prepared.temp_path.clone();
    let result = async {
        copy_preserved_live_tables_with_key(&temp_path, &live_path, key_hex).await?;
        // The live database is only quiesced after the replacement database
        // has been fully built, checksum-verified, and integrity-checked.
        crate::db::close_and_checkpoint_db().await;
        if let Err(error) = finalize_restore(&temp_path, &live_path, encrypted) {
            if let Err(reopen_error) = crate::db::reopen_database_after_restore_failure().await {
                tracing::error!(
                    %reopen_error,
                    "failed to reopen the local database after restore failure; restart required"
                );
            }
            return Err(error);
        }
        Ok::<(), BackupError>(())
    }
    .await;
    if let Err(error) = result {
        remove_sidecar_files(&temp_path);
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(prepared.preview)
}

fn finalize_restore(
    temp_path: &Path,
    live_path: &Path,
    encrypted: bool,
) -> Result<(), BackupError> {
    atomic_replace_database(temp_path, live_path)?;
    if let Err(error) = crate::db::sync_encryption_marker(live_path, encrypted) {
        tracing::warn!(
            %error,
            path = %live_path.display(),
            "could not update database encryption marker after restore; encrypted header remains authoritative"
        );
    }
    Ok(())
}

#[derive(Debug)]
struct PreparedRestore {
    preview: RestorePreview,
    temp_path: PathBuf,
}

struct TempRestoreGuard {
    path: Option<PathBuf>,
}

impl TempRestoreGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn keep(&mut self) {
        self.path = None;
    }
}

impl Drop for TempRestoreGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            remove_sidecar_files(&path);
            let _ = fs::remove_file(path);
        }
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_sidecar_files(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(path, suffix);
        if sidecar.exists() {
            let _ = fs::remove_file(sidecar);
        }
    }
}

#[cfg(test)]
async fn prepare_restore_database(
    archive_path: &Path,
    expected_checksum: &str,
    live_db_path: &Path,
) -> Result<PreparedRestore, BackupError> {
    prepare_restore_database_with_key(archive_path, expected_checksum, live_db_path, None).await
}

async fn prepare_restore_database_with_key(
    archive_path: &Path,
    expected_checksum: &str,
    live_db_path: &Path,
    encryption_key_hex: Option<&str>,
) -> Result<PreparedRestore, BackupError> {
    let parent = live_db_path.parent().ok_or(BackupError::Filesystem)?;
    fs::create_dir_all(parent).map_err(|_| BackupError::Filesystem)?;
    let live_name = live_db_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("stremio.db");
    let temp_path = parent.join(format!(".{live_name}.restore-{}.tmp", uuid::Uuid::new_v4()));
    let placeholder = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|_| BackupError::Filesystem)?;
    drop(placeholder);
    let mut guard = TempRestoreGuard::new(temp_path.clone());

    let db = crate::db::database_builder(&temp_path, encryption_key_hex)
        .build()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut conn = db.connect().map_err(|_| BackupError::Database)?;
    crate::db::initialize_schema_for_restore(&mut conn, &EXPORT_TABLES)
        .await
        .map_err(|_| BackupError::Database)?;
    let insert_sql: Vec<String> = EXPORT_TABLES
        .iter()
        .map(|table| {
            let columns = table_columns(table);
            let placeholders = std::iter::repeat_n("?", columns.len())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "INSERT INTO {table} ({}) VALUES ({placeholders})",
                columns.join(", ")
            )
        })
        .collect();

    let (sender, mut receiver) = mpsc::channel::<(usize, Vec<serde_json::Value>)>(64);
    let archive = archive_path.to_path_buf();
    let expected = expected_checksum.to_owned();
    let producer = tokio::task::spawn_blocking(move || {
        stream_archive_payload(&archive, Some(&expected), |table_index, row| {
            sender.blocking_send((table_index, row)).map_err(|_| ())
        })
    });

    let transaction = conn
        .transaction()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut inserted = vec![0usize; EXPORT_TABLES.len()];
    let mut insert_error = None;
    while let Some((table_index, row)) = receiver.recv().await {
        let Some(sql) = insert_sql.get(table_index) else {
            insert_error = Some(BackupError::InvalidArchive);
            break;
        };
        let values = row.into_iter().map(json_to_sql).collect::<Vec<_>>();
        match transaction.execute(sql, values).await {
            Ok(_) => inserted[table_index] = inserted[table_index].saturating_add(1),
            Err(_) => {
                insert_error = Some(BackupError::Database);
                break;
            }
        }
    }
    drop(receiver);
    let producer_result = producer.await.map_err(|_| BackupError::WorkerStopped)?;
    if let Some(error) = insert_error {
        return Err(error);
    }
    let (manifest, streamed_counts) = producer_result?;
    if inserted != streamed_counts {
        return Err(BackupError::InvalidArchive);
    }
    transaction
        .commit()
        .await
        .map_err(|_| BackupError::Database)?;

    crate::db::validate_foreign_keys(&conn)
        .await
        .map_err(|_| BackupError::InvalidArchive)?;
    let mut integrity = conn
        .query("PRAGMA integrity_check", ())
        .await
        .map_err(|_| BackupError::Database)?;
    if let Some(row) = integrity.next().await.map_err(|_| BackupError::Database)? {
        let status: String = row.get(0).map_err(|_| BackupError::Database)?;
        if !status.eq_ignore_ascii_case("ok") {
            return Err(BackupError::InvalidArchive);
        }
    }
    drop(integrity);
    let mut checkpoint = conn
        .query("PRAGMA wal_checkpoint(TRUNCATE);", ())
        .await
        .map_err(|_| BackupError::Database)?;
    while checkpoint
        .next()
        .await
        .map_err(|_| BackupError::Database)?
        .is_some()
    {}
    drop(checkpoint);
    drop(conn);
    drop(db);
    remove_sidecar_files(&temp_path);
    crate::db::restrict_database_file_permissions(&temp_path);
    guard.keep();
    Ok(PreparedRestore {
        preview: preview_from_counts(manifest, &inserted),
        temp_path,
    })
}

async fn read_preserved_key_value_table(
    conn: &turso::Connection,
    sql: &str,
) -> Result<Vec<(String, String)>, BackupError> {
    let mut rows = conn
        .query(sql, ())
        .await
        .map_err(|_| BackupError::Database)?;
    let mut values = Vec::new();
    while let Some(row) = rows.next().await.map_err(|_| BackupError::Database)? {
        let key: String = row.get(0).map_err(|_| BackupError::Database)?;
        let value: String = row.get(1).map_err(|_| BackupError::Database)?;
        values.push((key, value));
    }
    Ok(values)
}

/// Host-local settings (`settings`) and legacy `core_storage` are intentionally
/// not part of the portable backup payload. Preserve them from the old database
/// while the restored data is still isolated in the temporary database.
async fn copy_preserved_live_tables_with_key(
    temp_path: &Path,
    live_path: &Path,
    encryption_key_hex: Option<&str>,
) -> Result<(), BackupError> {
    // The live file may still be plaintext while the restore target is being
    // upgraded to encryption (or vice versa); open each with its own format.
    let live_key = match crate::db::database_file_state(live_path) {
        crate::db::DatabaseFileState::Encrypted => encryption_key_hex,
        crate::db::DatabaseFileState::Plaintext => None,
        crate::db::DatabaseFileState::Missing | crate::db::DatabaseFileState::Unknown => {
            encryption_key_hex
        }
    };
    let live_db = crate::db::database_builder(live_path, live_key)
        .build()
        .await
        .map_err(|_| BackupError::Database)?;
    let live_conn = live_db.connect().map_err(|_| BackupError::Database)?;
    let _ = live_conn.execute_batch("PRAGMA busy_timeout = 5000;").await;
    let settings =
        read_preserved_key_value_table(&live_conn, "SELECT key, value FROM settings").await?;
    let core_storage =
        read_preserved_key_value_table(&live_conn, "SELECT key, value FROM core_storage").await?;
    drop(live_conn);
    drop(live_db);

    let temp_db = crate::db::database_builder(temp_path, encryption_key_hex)
        .build()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut temp_conn = temp_db.connect().map_err(|_| BackupError::Database)?;
    let _ = temp_conn
        .execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")
        .await;
    let transaction = temp_conn
        .transaction()
        .await
        .map_err(|_| BackupError::Database)?;
    for (key, value) in settings {
        transaction
            .execute(
                "INSERT OR REPLACE INTO settings(key, value) VALUES (?, ?)",
                (key, value),
            )
            .await
            .map_err(|_| BackupError::Database)?;
    }
    for (key, value) in core_storage {
        transaction
            .execute(
                "INSERT OR REPLACE INTO core_storage(key, value) VALUES (?, ?)",
                (key, value),
            )
            .await
            .map_err(|_| BackupError::Database)?;
    }
    transaction
        .commit()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut checkpoint = temp_conn
        .query("PRAGMA wal_checkpoint(TRUNCATE);", ())
        .await
        .map_err(|_| BackupError::Database)?;
    while checkpoint
        .next()
        .await
        .map_err(|_| BackupError::Database)?
        .is_some()
    {}
    drop(checkpoint);
    drop(temp_conn);
    drop(temp_db);
    remove_sidecar_files(temp_path);
    Ok(())
}

pub(crate) fn atomic_replace_database(
    temp_path: &Path,
    live_path: &Path,
) -> Result<(), BackupError> {
    if temp_path.parent() != live_path.parent() || !temp_path.is_file() {
        return Err(BackupError::Filesystem);
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(live_path, suffix);
        if sidecar.exists() && fs::remove_file(&sidecar).is_err() {
            return Err(BackupError::Filesystem);
        }
    }
    remove_sidecar_files(temp_path);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let from: Vec<u16> = temp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let to: Vec<u16> = live_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Both paths are NUL-terminated UTF-16 buffers that remain alive
        // for this synchronous call; MoveFileExW performs no pointer retention.
        let replaced = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced == 0 {
            return Err(BackupError::Filesystem);
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp_path, live_path).map_err(|_| BackupError::Filesystem)?;
    }
    remove_sidecar_files(live_path);
    Ok(())
}

#[cfg(test)]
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
    let mut conn = crate::db::get_conn()
        .await
        .map_err(|_| BackupError::Database)?;
    // Read every table from one snapshot so concurrent profile/download writes
    // cannot produce cross-table inconsistencies that fail foreign-key checks
    // when the backup is restored.
    let transaction = conn
        .transaction()
        .await
        .map_err(|_| BackupError::Database)?;
    let mut tables = BTreeMap::new();
    for table in EXPORT_TABLES {
        let columns = table_columns(table);
        let sql = format!("SELECT {} FROM {table}", columns.join(", "));
        let mut cursor = transaction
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
    transaction
        .commit()
        .await
        .map_err(|_| BackupError::Database)?;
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
fn redact_core_auth_row(row: &mut [serde_json::Value]) {
    let columns = table_columns("profile_core_storage");
    let Some(key_idx) = columns.iter().position(|col| *col == "key") else {
        return;
    };
    let Some(value_idx) = columns.iter().position(|col| *col == "value") else {
        return;
    };
    if row.get(key_idx).and_then(serde_json::Value::as_str) != Some("profile") {
        return;
    }
    let Some(serde_json::Value::String(raw)) = row.get(value_idx) else {
        return;
    };
    let Ok(mut profile) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    let Some(auth) = profile.get_mut("auth") else {
        return;
    };
    let Some(auth_object) = auth.as_object_mut() else {
        return;
    };
    let Some(key) = auth_object.get_mut("key") else {
        return;
    };
    if key.is_null() || key.as_str() == Some(AUTH_VAULT_SENTINEL) {
        return;
    }
    *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
    if let Ok(serialized) = serde_json::to_string(&profile)
        && let Some(cell) = row.get_mut(value_idx)
    {
        *cell = serde_json::Value::String(serialized);
    }
}

/// Replaces any legacy plaintext Stremio session key inside exported
/// `profile_core_storage.profile` rows with the OS-vault sentinel. The actual
/// token is never placed in the backup database payload.
fn redact_core_auth_keys(payload: &mut DatabasePayload) {
    let Some(rows) = payload.tables.get_mut("profile_core_storage") else {
        return;
    };
    for row in rows {
        redact_core_auth_row(row);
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

fn sanitize_restored_download_state(state: &str) -> &'static str {
    match state {
        "paused" => "paused",
        "completed" => "completed",
        "failed" => "failed",
        "cancelled" => "cancelled",
        // Active states would auto-resume on startup, and unknown states fall
        // back to `Queued` when parsed, so normalize both to paused.
        _ => "paused",
    }
}

/// Restored download jobs are untrusted input: keep every file inside the
/// managed downloads directory, validate credential references, and never
/// auto-resume active jobs. Completed/failed/cancelled jobs keep their state
/// so restored completed downloads remain playable. Users can review and
/// resume paused jobs explicitly after restoring.
fn sanitize_restored_download_row(row: &mut [serde_json::Value]) -> Result<(), BackupError> {
    let columns = table_columns("download_jobs");
    let destination_idx = columns
        .iter()
        .position(|column| *column == "destination")
        .ok_or(BackupError::InvalidArchive)?;
    let state_idx = columns
        .iter()
        .position(|column| *column == "state")
        .ok_or(BackupError::InvalidArchive)?;
    let credential_idx = columns
        .iter()
        .position(|column| *column == "credential_ref")
        .ok_or(BackupError::InvalidArchive)?;
    let destination = row
        .get(destination_idx)
        .and_then(|cell| cell.as_str())
        .ok_or(BackupError::InvalidArchive)?;
    if !download_destination_is_contained(Path::new(destination)) {
        return Err(BackupError::InvalidArchive);
    }
    let credential_ref = row
        .get(credential_idx)
        .and_then(|cell| cell.as_str())
        .ok_or(BackupError::InvalidArchive)?;
    credential_store::CredentialRef::new(credential_ref)
        .map_err(|_| BackupError::InvalidArchive)?;
    let state = row
        .get(state_idx)
        .and_then(|cell| cell.as_str())
        .ok_or(BackupError::InvalidArchive)?;
    let normalized = sanitize_restored_download_state(state);
    if let Some(state) = row.get_mut(state_idx) {
        *state = serde_json::Value::String(normalized.to_owned());
    }
    Ok(())
}

fn sanitize_restored_local_root_row(row: &mut [serde_json::Value]) -> Result<(), BackupError> {
    let columns = table_columns("local_roots");
    let path_idx = columns
        .iter()
        .position(|column| *column == "path")
        .ok_or(BackupError::InvalidArchive)?;
    let path = row
        .get(path_idx)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or(BackupError::InvalidArchive)?;
    let path = Path::new(path);
    if !path.has_root()
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(BackupError::InvalidArchive);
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

struct PayloadSeed<'a, F> {
    on_row: &'a mut F,
}

impl<'de, F> DeserializeSeed<'de> for PayloadSeed<'_, F>
where
    F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PayloadVisitor<'a, F> {
            on_row: &'a mut F,
        }

        impl<'de, F> Visitor<'de> for PayloadVisitor<'_, F>
        where
            F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
        {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("backup database payload")
            }

            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut saw_tables = false;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "tables" => {
                            if saw_tables {
                                return Err(de::Error::custom("duplicate tables field"));
                            }
                            saw_tables = true;
                            map.next_value_seed(TablesSeed {
                                on_row: &mut *self.on_row,
                            })?;
                        }
                        _ => return Err(de::Error::custom("unknown backup payload field")),
                    }
                }
                if !saw_tables {
                    return Err(de::Error::custom("missing tables field"));
                }
                Ok(())
            }
        }

        deserializer.deserialize_map(PayloadVisitor {
            on_row: self.on_row,
        })
    }
}

struct TablesSeed<'a, F> {
    on_row: &'a mut F,
}

impl<'de, F> DeserializeSeed<'de> for TablesSeed<'_, F>
where
    F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TablesVisitor<'a, F> {
            on_row: &'a mut F,
        }

        impl<'de, F> Visitor<'de> for TablesVisitor<'_, F>
        where
            F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
        {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("backup tables map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut seen = HashSet::new();
                while let Some(table) = map.next_key::<String>()? {
                    let Some(table_index) = EXPORT_TABLES
                        .iter()
                        .position(|name| *name == table.as_str())
                    else {
                        return Err(de::Error::custom("unknown backup table"));
                    };
                    if !seen.insert(table) {
                        return Err(de::Error::custom("duplicate backup table"));
                    }
                    let columns_len = table_columns(EXPORT_TABLES[table_index]).len();
                    if columns_len == 0 {
                        return Err(de::Error::custom("invalid backup table"));
                    }
                    map.next_value_seed(RowsSeed {
                        table_index,
                        columns_len,
                        on_row: &mut *self.on_row,
                    })?;
                }
                Ok(())
            }
        }

        deserializer.deserialize_map(TablesVisitor {
            on_row: self.on_row,
        })
    }
}

struct RowsSeed<'a, F> {
    table_index: usize,
    columns_len: usize,
    on_row: &'a mut F,
}

impl<'de, F> DeserializeSeed<'de> for RowsSeed<'_, F>
where
    F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RowsVisitor<'a, F> {
            table_index: usize,
            columns_len: usize,
            on_row: &'a mut F,
        }

        impl<'de, F> Visitor<'de> for RowsVisitor<'_, F>
        where
            F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
        {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("backup rows array")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
            where
                A: SeqAccess<'de>,
            {
                while let Some(mut row) = seq.next_element_seed(RowSeed {
                    columns_len: self.columns_len,
                })? {
                    validate_and_sanitize_row(self.table_index, &mut row)
                        .map_err(|_| de::Error::custom("invalid backup row"))?;
                    (self.on_row)(self.table_index, row)
                        .map_err(|_| de::Error::custom("backup row consumer rejected row"))?;
                }
                Ok(())
            }
        }

        deserializer.deserialize_seq(RowsVisitor {
            table_index: self.table_index,
            columns_len: self.columns_len,
            on_row: self.on_row,
        })
    }
}

struct RowSeed {
    columns_len: usize,
}

impl<'de> DeserializeSeed<'de> for RowSeed {
    type Value = Vec<serde_json::Value>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RowVisitor {
            columns_len: usize,
        }

        impl<'de> Visitor<'de> for RowVisitor {
            type Value = Vec<serde_json::Value>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("backup row values")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut row = Vec::with_capacity(self.columns_len);
                while let Some(value) = seq.next_element::<serde_json::Value>()? {
                    if row.len() >= self.columns_len {
                        return Err(de::Error::custom("backup row has too many columns"));
                    }
                    row.push(value);
                }
                if row.len() != self.columns_len {
                    return Err(de::Error::custom("backup row has too few columns"));
                }
                Ok(row)
            }
        }

        deserializer.deserialize_seq(RowVisitor {
            columns_len: self.columns_len,
        })
    }
}

fn validate_and_sanitize_row(
    table_index: usize,
    row: &mut [serde_json::Value],
) -> Result<(), BackupError> {
    let table = EXPORT_TABLES
        .get(table_index)
        .copied()
        .ok_or(BackupError::InvalidArchive)?;
    let columns = table_columns(table);
    if columns.is_empty() || row.len() != columns.len() {
        return Err(BackupError::InvalidArchive);
    }
    match table {
        "local_profiles" => {
            let pin_idx = columns
                .iter()
                .position(|column| *column == "pin_hash")
                .ok_or(BackupError::InvalidArchive)?;
            if row.get(pin_idx).is_some_and(|cell| !cell.is_null()) {
                return Err(BackupError::InvalidArchive);
            }
        }
        "profile_core_storage" => redact_core_auth_row(row),
        "download_jobs" => sanitize_restored_download_row(row)?,
        "local_roots" => sanitize_restored_local_root_row(row)?,
        _ => {}
    }
    Ok(())
}

fn stream_archive_payload<F>(
    path: &Path,
    expected_checksum: Option<&str>,
    mut on_row: F,
) -> Result<(BackupManifestV1, Vec<usize>), BackupError>
where
    F: FnMut(usize, Vec<serde_json::Value>) -> Result<(), ()>,
{
    const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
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
    if let Some(expected) = expected_checksum
        && manifest.payload_checksum != expected
    {
        return Err(BackupError::Integrity);
    }
    if manifest
        .table_rows
        .keys()
        .any(|table| !EXPORT_TABLES.contains(&table.as_str()))
    {
        return Err(BackupError::InvalidArchive);
    }
    let mut counts = vec![0usize; EXPORT_TABLES.len()];
    let checksum = {
        let file = archive
            .by_name("database.json")
            .map_err(|_| BackupError::InvalidArchive)?;
        let mut reader = HashingReader::new(file.take(MAX_BACKUP_DATABASE_BYTES as u64 + 1));
        {
            let mut wrapped = |table_index: usize, row: Vec<serde_json::Value>| -> Result<(), ()> {
                if let Some(count) = counts.get_mut(table_index) {
                    *count = count.saturating_add(1);
                }
                on_row(table_index, row)
            };
            let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
            PayloadSeed {
                on_row: &mut wrapped,
            }
            .deserialize(&mut deserializer)
            .map_err(|_| BackupError::InvalidArchive)?;
            deserializer
                .end()
                .map_err(|_| BackupError::InvalidArchive)?;
        }
        let mut tail = [0u8; 256];
        loop {
            let read = reader
                .read(&mut tail)
                .map_err(|_| BackupError::Filesystem)?;
            if read == 0 {
                break;
            }
        }
        if reader.bytes_read() > MAX_BACKUP_DATABASE_BYTES as u64 {
            return Err(BackupError::InvalidArchive);
        }
        reader.finalize().to_hex().to_string()
    };
    if checksum != manifest.payload_checksum {
        return Err(BackupError::Integrity);
    }
    for (index, table) in EXPORT_TABLES.iter().enumerate() {
        if let Some(expected) = manifest.table_rows.get(*table)
            && *expected != counts[index]
        {
            return Err(BackupError::InvalidArchive);
        }
    }
    Ok((manifest, counts))
}

fn preview_from_counts(manifest: BackupManifestV1, counts: &[usize]) -> RestorePreview {
    let count = |table: &str| {
        EXPORT_TABLES
            .iter()
            .position(|candidate| *candidate == table)
            .and_then(|index| counts.get(index).copied())
            .unwrap_or(0)
    };
    RestorePreview {
        profile_count: count("local_profiles"),
        download_count: count("download_jobs"),
        local_media_count: count("local_media_items"),
        manifest,
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    bytes_read: u64,
}

impl<R> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_read: 0,
        }
    }

    fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    fn finalize(self) -> blake3::Hash {
        self.hasher.finalize()
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.bytes_read = self.bytes_read.saturating_add(read as u64);
        self.hasher.update(&buffer[..read]);
        Ok(read)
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
        row[7] = serde_json::json!("download/unit-test");
        sanitize_restored_download_row(&mut row).expect("valid destination");
        assert_eq!(row[5], "paused");

        row[5] = serde_json::json!("completed");
        sanitize_restored_download_row(&mut row).expect("completed job stays playable");
        assert_eq!(row[5], "completed");

        row[5] = serde_json::json!("unexpected-state");
        sanitize_restored_download_row(&mut row).expect("unknown state is normalized");
        assert_eq!(row[5], "paused");

        row[4] = serde_json::json!(outside.to_string_lossy());
        assert_eq!(
            sanitize_restored_download_row(&mut row),
            Err(BackupError::InvalidArchive)
        );

        row[4] = serde_json::json!(inside.to_string_lossy());
        row[7] = serde_json::json!("../invalid-ref");
        assert_eq!(
            sanitize_restored_download_row(&mut row),
            Err(BackupError::InvalidArchive)
        );
    }

    #[test]
    fn restored_local_roots_require_rooted_paths_without_traversal() {
        let columns = table_columns("local_roots");
        let path_idx = columns
            .iter()
            .position(|column| *column == "path")
            .expect("local_roots path column");
        let mut row = vec![serde_json::Value::Null; columns.len()];
        row[path_idx] = serde_json::json!("/media/Shows");
        sanitize_restored_local_root_row(&mut row).expect("rooted path is accepted");
        for invalid in ["", "relative/path", "/media/../secret"] {
            row[path_idx] = serde_json::json!(invalid);
            assert_eq!(
                sanitize_restored_local_root_row(&mut row),
                Err(BackupError::InvalidArchive),
                "root path `{invalid}` must be rejected"
            );
        }
        row[path_idx] = serde_json::Value::Null;
        assert_eq!(
            sanitize_restored_local_root_row(&mut row),
            Err(BackupError::InvalidArchive)
        );
    }

    #[test]
    fn restored_download_states_only_normalize_active_or_unknown_values() {
        for state in ["queued", "resolving", "downloading", "mystery"] {
            assert_eq!(sanitize_restored_download_state(state), "paused");
        }
        for state in ["paused", "completed", "failed", "cancelled"] {
            assert_eq!(sanitize_restored_download_state(state), state);
        }
    }

    fn write_test_archive(
        path: &Path,
        database_json: &str,
        checksum_override: Option<&str>,
        table_rows: BTreeMap<String, usize>,
    ) -> String {
        let checksum = blake3::hash(database_json.as_bytes()).to_hex().to_string();
        let manifest = BackupManifestV1 {
            version: BACKUP_VERSION,
            application_version: "test".to_owned(),
            created_at: 1,
            includes_secrets: false,
            payload_checksum: checksum_override
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| checksum.clone()),
            table_rows,
        };
        let manifest_json = serde_json::to_vec(&manifest).expect("manifest json");
        let file = File::create(path).expect("archive file");
        let mut archive = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        archive
            .start_file("manifest.json", options)
            .expect("manifest");
        archive.write_all(&manifest_json).expect("manifest write");
        archive
            .start_file("database.json", options)
            .expect("database");
        archive
            .write_all(database_json.as_bytes())
            .expect("database write");
        archive.finish().expect("archive finish");
        checksum
    }

    #[tokio::test]
    async fn streaming_restore_builds_isolated_database_and_swaps_atomically() {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-restore-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("backup.zip");
        let live_path = dir.join("stremio.db");
        fs::write(&live_path, b"old-live-database-bytes").expect("old live");
        let payload = r#"{"tables":{"local_profiles":[["p1","Viewer",null,"owner",null,100,100]],"app_state":[["active_profile_id","p1"]]}}"#;
        let checksum = write_test_archive(
            &archive,
            payload,
            None,
            BTreeMap::from([
                ("local_profiles".to_owned(), 1),
                ("app_state".to_owned(), 1),
            ]),
        );
        let prepared = prepare_restore_database(&archive, &checksum, &live_path)
            .await
            .expect("prepared restore");
        assert_eq!(prepared.preview.profile_count, 1);
        assert_eq!(prepared.preview.download_count, 0);
        assert_eq!(prepared.preview.local_media_count, 0);
        assert!(prepared.temp_path.is_file());
        assert_eq!(
            fs::read(&live_path).expect("live bytes"),
            b"old-live-database-bytes",
            "live database must not be modified while preparing"
        );
        atomic_replace_database(&prepared.temp_path, &live_path).expect("atomic swap");
        assert!(!prepared.temp_path.exists());
        let db = turso::Builder::new_local(live_path.to_string_lossy().as_ref())
            .build()
            .await
            .expect("open swapped db");
        let conn = db.connect().expect("connect swapped db");
        let mut rows = conn
            .query("SELECT id, name, role FROM local_profiles", ())
            .await
            .expect("query restored profiles");
        let row = rows
            .next()
            .await
            .expect("row read")
            .expect("restored profile row");
        assert_eq!(row.get::<String>(0).expect("id"), "p1");
        assert_eq!(row.get::<String>(1).expect("name"), "Viewer");
        assert_eq!(row.get::<String>(2).expect("role"), "owner");
        let mut active = conn
            .query(
                "SELECT value FROM app_state WHERE key = 'active_profile_id'",
                (),
            )
            .await
            .expect("query app_state");
        let active_row = active
            .next()
            .await
            .expect("active read")
            .expect("active row");
        assert_eq!(active_row.get::<String>(0).expect("active value"), "p1");
        drop(rows);
        drop(active);
        drop(conn);
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interrupted_streaming_restore_leaves_live_database_intact_and_cleans_temp() {
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-restore-fail-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("backup.zip");
        let live_path = dir.join("stremio.db");
        fs::write(&live_path, b"precious-old-database").expect("old live");
        let mut payload = String::from("{\"tables\":{\"local_profiles\":[");
        for index in 0..180 {
            if index > 0 {
                payload.push(',');
            }
            payload.push_str(&format!(
                "[\"p{index}\",\"Viewer {index}\",null,\"owner\",null,100,100]"
            ));
        }
        payload.push_str("]}}");
        // Truncate mid-array so rows are streamed and inserted before the parse fails.
        let truncated = payload[..payload.len() - 12].to_owned();
        let checksum = blake3::hash(truncated.as_bytes()).to_hex().to_string();
        write_test_archive(&archive, &truncated, Some(&checksum), BTreeMap::new());
        let error = prepare_restore_database(&archive, &checksum, &live_path)
            .await
            .expect_err("truncated payload must fail");
        assert_eq!(error, BackupError::InvalidArchive);
        assert_eq!(
            fs::read(&live_path).expect("live bytes"),
            b"precious-old-database"
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".restore-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary restore database leaked");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn streaming_restore_rejects_checksum_mismatch_without_touching_live_database() {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-restore-bad-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("backup.zip");
        let live_path = dir.join("stremio.db");
        fs::write(&live_path, b"old-db").expect("old live");
        let payload =
            r#"{"tables":{"local_profiles":[["p1","Viewer",null,"owner",null,100,100]]}}"#;
        write_test_archive(&archive, payload, Some("wrong-checksum"), BTreeMap::new());
        let error = prepare_restore_database(&archive, "wrong-checksum", &live_path)
            .await
            .expect_err("checksum mismatch must fail");
        assert_eq!(error, BackupError::Integrity);
        assert_eq!(fs::read(&live_path).expect("live bytes"), b"old-db");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_replace_missing_temp_keeps_live_database() {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-swap-fail-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        let live_path = dir.join("stremio.db");
        fs::write(&live_path, b"old-db").expect("old live");
        assert_eq!(
            atomic_replace_database(&dir.join("missing.tmp"), &live_path),
            Err(BackupError::Filesystem)
        );
        assert_eq!(fs::read(&live_path).expect("live bytes"), b"old-db");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn encrypted_restore_keeps_target_encrypted_and_recreates_marker() {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-restore-enc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("backup.zip");
        let live_path = dir.join("stremio.db");
        let store = credential_store::MemoryCredentialStore::default();
        let key = crate::db::load_or_create_database_key(&store)
            .await
            .expect("database key");
        {
            let (db, _) = crate::db::open_or_migrate_database(&live_path, &store)
                .await
                .expect("create encrypted live database");
            let conn = db.connect().expect("connect encrypted live database");
            conn.execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE core_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO settings(key, value) VALUES ('theme', 'preserved-secret-canary');
                 INSERT INTO core_storage(key, value) VALUES ('legacy', 'preserved-core');",
            )
            .await
            .expect("seed preserved live tables");
            let mut rows = conn
                .query("PRAGMA wal_checkpoint(TRUNCATE);", ())
                .await
                .expect("checkpoint live");
            while rows.next().await.expect("checkpoint row").is_some() {}
            drop(rows);
            drop(conn);
            drop(db);
        }
        let payload = r#"{"tables":{"local_profiles":[["p1","Restored-Viewer-Canary",null,"owner",null,100,100]],"app_state":[["active_profile_id","p1"]]}}"#;
        let checksum = write_test_archive(
            &archive,
            payload,
            None,
            BTreeMap::from([
                ("local_profiles".to_owned(), 1),
                ("app_state".to_owned(), 1),
            ]),
        );
        let prepared =
            prepare_restore_database_with_key(&archive, &checksum, &live_path, Some(key.as_str()))
                .await
                .expect("prepare encrypted restore");
        assert_eq!(
            crate::db::database_file_state(&prepared.temp_path),
            crate::db::DatabaseFileState::Encrypted
        );
        copy_preserved_live_tables_with_key(&prepared.temp_path, &live_path, Some(key.as_str()))
            .await
            .expect("copy preserved live tables");
        let marker = crate::db::database_encryption_marker_path(&live_path);
        fs::remove_file(&marker).expect("remove marker before swap");
        finalize_restore(&prepared.temp_path, &live_path, true)
            .expect("finalize encrypted restore");
        assert!(!prepared.temp_path.exists());
        assert_eq!(
            crate::db::database_file_state(&live_path),
            crate::db::DatabaseFileState::Encrypted
        );
        assert!(
            marker.is_file(),
            "restore must recreate the encryption marker"
        );

        let bytes = fs::read(&live_path).expect("read restored database bytes");
        for canary in [
            b"Restored-Viewer-Canary".as_slice(),
            b"preserved-secret-canary".as_slice(),
        ] {
            assert!(
                !bytes.windows(canary.len()).any(|window| window == canary),
                "plaintext canary leaked into restored encrypted database"
            );
        }

        let db = crate::db::database_builder(&live_path, Some(key.as_str()))
            .build()
            .await
            .expect("reopen restored encrypted database");
        let conn = db.connect().expect("connect restored encrypted database");
        let mut rows = conn
            .query("SELECT name FROM local_profiles WHERE id = 'p1'", ())
            .await
            .expect("query restored profile");
        let row = rows.next().await.unwrap().expect("restored profile row");
        assert_eq!(
            row.get::<String>(0).expect("restored profile name"),
            "Restored-Viewer-Canary"
        );
        drop(rows);
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'theme'", ())
            .await
            .expect("query preserved settings");
        let row = rows.next().await.unwrap().expect("preserved settings row");
        assert_eq!(
            row.get::<String>(0).expect("preserved setting value"),
            "preserved-secret-canary"
        );
        drop(rows);
        let mut rows = conn
            .query("SELECT value FROM core_storage WHERE key = 'legacy'", ())
            .await
            .expect("query preserved core storage");
        let row = rows.next().await.unwrap().expect("preserved core row");
        assert_eq!(
            row.get::<String>(0).expect("preserved core value"),
            "preserved-core"
        );
        drop(rows);
        let mut integrity = conn
            .query("PRAGMA integrity_check", ())
            .await
            .expect("integrity check restored database");
        let status = integrity
            .next()
            .await
            .unwrap()
            .expect("integrity status row")
            .get::<String>(0)
            .expect("integrity status");
        assert!(status.eq_ignore_ascii_case("ok"));
        drop(integrity);
        drop(conn);
        drop(db);

        assert!(
            turso::Builder::new_local(live_path.to_string_lossy().as_ref())
                .build()
                .await
                .is_err(),
            "restored encrypted database must not open as plaintext"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn streaming_preview_counts_rows_without_materializing_payload() {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-preview-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("backup.zip");
        let payload = r#"{"tables":{"local_profiles":[["p1","Viewer",null,"owner",null,100,100]],"app_state":[["active_profile_id","p1"]]}}"#;
        write_test_archive(&archive, payload, None, BTreeMap::new());
        let preview = preview_restore(&archive).await.expect("preview");
        assert_eq!(preview.profile_count, 1);
        assert_eq!(preview.download_count, 0);
        assert_eq!(preview.local_media_count, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
