use crate::db_pool::{ConnectionPool, PooledConnection, configured_pool_size};
use credential_store::{CredentialError, CredentialRef, CredentialStore, SecretKind, SecretValue};
use rand::Rng;
use std::io::{Read, Write};
use std::sync::{
    Mutex, MutexGuard, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};
use turso::{Builder, Connection, Database};
use zeroize::{Zeroize, Zeroizing};

static DB: OnceLock<Mutex<Option<Database>>> = OnceLock::new();
static DB_POOL: OnceLock<Mutex<Option<std::sync::Arc<ConnectionPool>>>> = OnceLock::new();
static DATABASE_ENCRYPTION_KEY: OnceLock<Mutex<Option<Zeroizing<String>>>> = OnceLock::new();
static LOG_INSERTS_SINCE_CLEANUP: AtomicUsize = AtomicUsize::new(0);

const DB_BUSY_TIMEOUT_MS: u64 = crate::db_pool::DB_BUSY_TIMEOUT_MS;
const SHUTDOWN_CHECKPOINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_LOG_ROWS: i64 = 10_000;
const LOG_CLEANUP_INTERVAL: usize = 64;
const LATEST_SCHEMA_VERSION: i64 = 3;

pub(crate) const DATABASE_ENCRYPTION_KEY_REFERENCE: &str = "database/encryption-key";
// The vault backend addresses entries by reference; the kind is retained for
// the shared credential-store API but does not affect keyring storage.
const DATABASE_ENCRYPTION_KEY_KIND: SecretKind = SecretKind::ProviderApiKey;
const DATABASE_ENCRYPTION_CIPHER: &str = "aegis256";
const DATABASE_ENCRYPTION_MARKER_FILE: &str = ".database-encrypted-v1";
const DATABASE_ENCRYPTION_MARKER_CONTENT: &[u8] = b"turso:aegis256:v1\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DatabaseFileState {
    Missing,
    Plaintext,
    Encrypted,
    Unknown,
}

pub(crate) fn database_file_state(database_path: &Path) -> DatabaseFileState {
    let mut file = match fs::File::open(database_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return DatabaseFileState::Missing;
        }
        Err(_) => return DatabaseFileState::Unknown,
    };
    let mut header = [0_u8; 16];
    let read = match file.read(&mut header) {
        Ok(read) => read,
        Err(_) => return DatabaseFileState::Unknown,
    };
    if read == 0 {
        return DatabaseFileState::Missing;
    }
    if header[..read].starts_with(b"SQLite format 3\0") {
        return DatabaseFileState::Plaintext;
    }
    if header[..read].starts_with(b"Turso") {
        return DatabaseFileState::Encrypted;
    }
    DatabaseFileState::Unknown
}

pub(crate) fn database_encryption_marker_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(DATABASE_ENCRYPTION_MARKER_FILE)
}

pub(crate) fn sync_encryption_marker(database_path: &Path, encrypted: bool) -> anyhow::Result<()> {
    let marker = database_encryption_marker_path(database_path);
    if encrypted {
        fs::write(&marker, DATABASE_ENCRYPTION_MARKER_CONTENT)?;
        restrict_database_file_permissions(&marker);
    } else {
        match fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn restrict_database_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn database_key_reference() -> anyhow::Result<CredentialRef> {
    CredentialRef::new(DATABASE_ENCRYPTION_KEY_REFERENCE)
        .map_err(|error| anyhow::anyhow!("invalid database encryption key reference: {error}"))
}

fn normalize_database_key(bytes: &[u8], source: &str) -> anyhow::Result<Zeroizing<String>> {
    if bytes.len() == 32 {
        let mut raw = bytes.to_vec();
        let key = Zeroizing::new(hex::encode(&raw));
        raw.zeroize();
        return Ok(key);
    }
    if bytes.len() != 64 || !bytes.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow::anyhow!(
            "{source} contains an invalid 256-bit database encryption key"
        ));
    }
    let mut key =
        Zeroizing::new(String::from_utf8(bytes.to_vec()).map_err(|_| {
            anyhow::anyhow!("{source} contains a non-UTF-8 database encryption key")
        })?);
    key.make_ascii_lowercase();
    Ok(key)
}

fn generate_database_key() -> Zeroizing<String> {
    let mut bytes = [0_u8; 32];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut bytes);
    let key = Zeroizing::new(hex::encode(bytes));
    bytes.zeroize();
    key
}

pub(crate) async fn load_or_create_database_key(
    store: &dyn CredentialStore,
) -> anyhow::Result<Zeroizing<String>> {
    let reference = database_key_reference()?;
    match store.get(&reference).await {
        Ok(secret) => normalize_database_key(secret.expose(), "OS credential vault entry"),
        Err(CredentialError::Missing) => {
            let key = generate_database_key();
            store
                .put(
                    &reference,
                    DATABASE_ENCRYPTION_KEY_KIND,
                    SecretValue::new(key.as_bytes().to_vec()),
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "could not store database encryption key in the OS credential vault: {error}"
                    )
                })?;
            Ok(key)
        }
        Err(error) => Err(anyhow::anyhow!(
            "could not read database encryption key from the OS credential vault: {error}"
        )),
    }
}

async fn load_existing_database_key(
    store: &dyn CredentialStore,
) -> anyhow::Result<Option<Zeroizing<String>>> {
    let reference = database_key_reference()?;
    match store.get(&reference).await {
        Ok(secret) => {
            normalize_database_key(secret.expose(), "OS credential vault entry").map(Some)
        }
        Err(CredentialError::Missing) => Ok(None),
        Err(error) => Err(anyhow::anyhow!(
            "could not read database encryption key from the OS credential vault: {error}"
        )),
    }
}

pub(crate) fn database_builder(database_path: &Path, encryption_key_hex: Option<&str>) -> Builder {
    let path = database_path.to_string_lossy().into_owned();
    match encryption_key_hex {
        Some(hexkey) => Builder::new_local(&path)
            .experimental_encryption(true)
            .with_encryption(turso::EncryptionOpts {
                cipher: DATABASE_ENCRYPTION_CIPHER.to_owned(),
                hexkey: hexkey.to_owned(),
            }),
        None => Builder::new_local(&path),
    }
}

fn active_key_slot() -> &'static Mutex<Option<Zeroizing<String>>> {
    DATABASE_ENCRYPTION_KEY.get_or_init(|| Mutex::new(None))
}

fn set_active_database_key(key: Option<Zeroizing<String>>) {
    *lock_slot(active_key_slot()) = key;
}

pub(crate) fn active_database_encryption_key() -> Option<Zeroizing<String>> {
    lock_slot(active_key_slot()).clone()
}

async fn open_encrypted_database(database_path: &Path, key_hex: &str) -> anyhow::Result<Database> {
    database_builder(database_path, Some(key_hex))
        .build()
        .await
        .map_err(|error| anyhow::anyhow!("failed to open encrypted local database: {error}"))
}

async fn open_plaintext_database(database_path: &Path) -> anyhow::Result<Database> {
    database_builder(database_path, None)
        .build()
        .await
        .map_err(|error| anyhow::anyhow!("failed to open plaintext local database: {error}"))
}

fn database_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

fn remove_database_sidecar_files(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = database_sidecar_path(path, suffix);
        if sidecar.is_file() {
            let _ = fs::remove_file(sidecar);
        }
    }
}

struct MigrationTempGuard {
    path: Option<PathBuf>,
}

impl MigrationTempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for MigrationTempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            remove_database_sidecar_files(&path);
            let _ = fs::remove_file(path);
        }
    }
}

struct EncryptionSafetyBackup {
    directory: PathBuf,
    file: PathBuf,
}

struct SafetyBackupGuard {
    directory: Option<PathBuf>,
}

impl SafetyBackupGuard {
    fn new(backup: &EncryptionSafetyBackup) -> Self {
        Self {
            directory: Some(backup.directory.clone()),
        }
    }

    fn keep(&mut self) {
        self.directory = None;
    }
}

impl Drop for SafetyBackupGuard {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            match fs::remove_dir_all(&directory) {
                Ok(()) => tracing::info!(
                    path = %directory.display(),
                    "removed pre-encryption safety backup after successful migration"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    %error,
                    path = %directory.display(),
                    "could not remove pre-encryption safety backup"
                ),
            }
        }
    }
}

pub(crate) async fn open_or_migrate_database(
    database_path: &Path,
    store: &dyn CredentialStore,
) -> anyhow::Result<(Database, Option<Zeroizing<String>>)> {
    match database_file_state(database_path) {
        DatabaseFileState::Missing => {
            let encrypted = async {
                let key = load_or_create_database_key(store).await?;
                let db = open_encrypted_database(database_path, &key).await?;
                Ok::<_, anyhow::Error>((db, key))
            }
            .await;
            match encrypted {
                Ok((db, key)) => {
                    if let Err(error) = sync_encryption_marker(database_path, true) {
                        tracing::warn!(
                            %error,
                            path = %database_path.display(),
                            "could not write database encryption marker"
                        );
                    }
                    tracing::info!(
                        path = %database_path.display(),
                        "created encrypted local database"
                    );
                    Ok((db, Some(key)))
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %database_path.display(),
                        "encrypted database initialization failed; falling back to plaintext local database"
                    );
                    if let Err(marker_error) = sync_encryption_marker(database_path, false) {
                        tracing::warn!(%marker_error, "could not remove database encryption marker");
                    }
                    let db = open_plaintext_database(database_path).await?;
                    Ok((db, None))
                }
            }
        }
        DatabaseFileState::Encrypted => {
            let key = load_existing_database_key(store)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "local database is encrypted but its key is missing from the OS credential vault; restore a backup archive or start with a new data folder (the encrypted data cannot be recovered without its key)"
                    )
                })?;
            let db = open_encrypted_database(database_path, &key).await?;
            cleanup_legacy_plaintext_backups(database_path);
            if let Err(error) = sync_encryption_marker(database_path, true) {
                tracing::warn!(
                    %error,
                    path = %database_path.display(),
                    "could not refresh database encryption marker"
                );
            }
            tracing::info!(
                path = %database_path.display(),
                "opened encrypted local database"
            );
            Ok((db, Some(key)))
        }
        DatabaseFileState::Plaintext => {
            if database_encryption_marker_path(database_path).exists() {
                tracing::warn!(
                    path = %database_path.display(),
                    "found stale encryption marker beside plaintext database; removing it"
                );
                let _ = sync_encryption_marker(database_path, false);
            }
            match migrate_plaintext_database(database_path, store).await {
                Ok((db, key)) => {
                    if let Err(error) = sync_encryption_marker(database_path, true) {
                        tracing::warn!(
                            %error,
                            path = %database_path.display(),
                            "could not write database encryption marker"
                        );
                    }
                    tracing::info!(
                        path = %database_path.display(),
                        "migrated plaintext local database to encrypted storage"
                    );
                    Ok((db, Some(key)))
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %database_path.display(),
                        "database encryption migration failed; continuing with plaintext local database"
                    );
                    let _ = sync_encryption_marker(database_path, false);
                    let db = open_plaintext_database(database_path).await.map_err(|plain_error| {
                        anyhow::anyhow!(
                            "database encryption migration failed ({error}) and plaintext fallback could not open: {plain_error}"
                        )
                    })?;
                    Ok((db, None))
                }
            }
        }
        DatabaseFileState::Unknown => Err(anyhow::anyhow!(
            "local database at {} has an unrecognized file format",
            database_path.display()
        )),
    }
}

async fn checkpoint_plaintext_database(database_path: &Path) -> anyhow::Result<()> {
    let db = database_builder(database_path, None).build().await?;
    let conn = db.connect()?;
    conn.execute_batch(&format!("PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};"))
        .await?;
    let mut rows = conn.query("PRAGMA wal_checkpoint(TRUNCATE);", ()).await?;
    if let Some(row) = rows.next().await? {
        let busy: i64 = row.get(0)?;
        let log_frames: i64 = row.get(1)?;
        let checkpointed_frames: i64 = row.get(2)?;
        if busy != 0 || (log_frames > 0 && checkpointed_frames < log_frames) {
            return Err(anyhow::anyhow!(
                "source database WAL checkpoint was incomplete ({busy}, {log_frames}, {checkpointed_frames}) before encryption migration"
            ));
        }
    }
    drop(rows);
    drop(conn);
    drop(db);
    Ok(())
}

fn create_encryption_migration_backup(
    database_path: &Path,
) -> anyhow::Result<EncryptionSafetyBackup> {
    let parent = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let directory = parent
        .join("database-backups")
        .join(format!("encryption-migration-{timestamp}-{}", &unique[..8]));
    fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    }
    let filename = database_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("database path has no filename"))?;
    let backup_path = directory.join(filename);
    fs::copy(database_path, &backup_path)?;
    restrict_database_file_permissions(&backup_path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = database_sidecar_path(database_path, suffix);
        if sidecar.is_file() {
            let backup_sidecar = directory.join(database_sidecar_path(Path::new(filename), suffix));
            fs::copy(&sidecar, &backup_sidecar)?;
            restrict_database_file_permissions(&backup_sidecar);
        }
    }
    tracing::info!(
        path = %backup_path.display(),
        "created pre-encryption database safety backup"
    );
    Ok(EncryptionSafetyBackup {
        directory,
        file: backup_path,
    })
}

fn migration_temp_path(database_path: &Path) -> PathBuf {
    let parent = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = database_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("stremio.db");
    parent.join(format!(
        ".{name}.encrypt-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ))
}

fn quote_sqlite_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

struct ForeignKeyColumn {
    seq: i64,
    parent_table: String,
    child_column: String,
    parent_column: String,
}

async fn parent_primary_key_columns(conn: &Connection, table: &str) -> anyhow::Result<Vec<String>> {
    let pragma = format!("PRAGMA table_info('{}')", table.replace('\'', "''"));
    let mut rows = conn.query(&pragma, ()).await?;
    let mut columns = Vec::new();
    while let Some(row) = rows.next().await? {
        let name: String = row.get(1)?;
        let pk: i64 = row.get(5)?;
        if pk > 0 {
            columns.push((pk, name));
        }
    }
    columns.sort_by_key(|(pk, _)| *pk);
    Ok(columns.into_iter().map(|(_, name)| name).collect())
}

/// Turso 0.7 does not implement SQLite's `PRAGMA foreign_key_check`, so
/// silently accepts it without reporting violations. Validate foreign keys
/// explicitly via `PRAGMA foreign_key_list` and anti-join probes instead.
pub(crate) async fn validate_foreign_keys(conn: &Connection) -> anyhow::Result<()> {
    let mut table_rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            (),
        )
        .await?;
    let mut tables = Vec::new();
    while let Some(row) = table_rows.next().await? {
        let name: String = row.get(0)?;
        if !name.is_empty() {
            tables.push(name);
        }
    }
    drop(table_rows);

    for table in tables {
        let pragma = format!("PRAGMA foreign_key_list('{}')", table.replace('\'', "''"));
        let mut rows = conn.query(&pragma, ()).await?;
        let mut constraints: BTreeMap<i64, Vec<ForeignKeyColumn>> = BTreeMap::new();
        while let Some(row) = rows.next().await? {
            let id: i64 = row.get(0)?;
            let column = ForeignKeyColumn {
                seq: row.get(1)?,
                parent_table: row.get(2)?,
                child_column: row.get(3)?,
                parent_column: row.get(4)?,
            };
            constraints.entry(id).or_default().push(column);
        }
        drop(rows);

        for (id, mut columns) in constraints {
            columns.sort_by_key(|column| column.seq);
            let Some(first) = columns.first() else {
                continue;
            };
            let parent_table = first.parent_table.clone();
            let parent_columns = if columns
                .iter()
                .all(|column| !column.parent_column.is_empty())
            {
                columns
                    .iter()
                    .map(|column| column.parent_column.clone())
                    .collect::<Vec<_>>()
            } else {
                parent_primary_key_columns(conn, &parent_table).await?
            };
            if parent_columns.len() != columns.len() {
                return Err(anyhow::anyhow!(
                    "foreign key {id} on table `{table}` cannot be validated against `{parent_table}`"
                ));
            }
            let not_null = columns
                .iter()
                .map(|column| {
                    format!(
                        "child_row.{} IS NOT NULL",
                        quote_sqlite_identifier(&column.child_column)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let matched = columns
                .iter()
                .zip(&parent_columns)
                .map(|(column, parent_column)| {
                    format!(
                        "parent_row.{} = child_row.{}",
                        quote_sqlite_identifier(parent_column),
                        quote_sqlite_identifier(&column.child_column)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT 1 FROM {} AS child_row WHERE {not_null} AND NOT EXISTS (SELECT 1 FROM {} AS parent_row WHERE {matched}) LIMIT 1",
                quote_sqlite_identifier(&table),
                quote_sqlite_identifier(&parent_table)
            );
            let mut violation = conn.query(&sql, ()).await?;
            if violation.next().await?.is_some() {
                return Err(anyhow::anyhow!(
                    "foreign key {id} violation in table `{table}` referencing `{parent_table}`"
                ));
            }
        }
    }
    Ok(())
}

async fn copy_sqlite_sequence(source: &Connection, target: &Connection) {
    let Ok(mut rows) = source
        .query("SELECT name, seq FROM sqlite_sequence", ())
        .await
    else {
        return;
    };
    let mut sequences = Vec::new();
    while let Ok(Some(row)) = rows.next().await {
        let (Ok(name), Ok(seq)) = (row.get::<String>(0), row.get::<i64>(1)) else {
            break;
        };
        sequences.push((name, seq));
    }
    drop(rows);
    for (name, seq) in sequences {
        let _ = target
            .execute(
                "UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = ?",
                (seq, name),
            )
            .await;
    }
}

async fn query_table_row_count(conn: &Connection, table: &str) -> anyhow::Result<i64> {
    let quoted = quote_sqlite_identifier(table);
    let mut rows = conn
        .query(&format!("SELECT COUNT(*) FROM {quoted}"), ())
        .await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow::anyhow!("count query for table `{table}` returned no row"))?;
    Ok(row.get(0)?)
}

async fn copy_plaintext_to_encrypted_database(
    source_path: &Path,
    target_path: &Path,
    key_hex: &str,
) -> anyhow::Result<()> {
    let source_db = database_builder(source_path, None).build().await?;
    let source_conn = source_db.connect()?;
    source_conn
        .execute_batch(&format!("PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};"))
        .await?;

    let target_db = database_builder(target_path, Some(key_hex)).build().await?;
    let mut target_conn = target_db.connect()?;
    target_conn
        .execute_batch(&format!(
            "PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};
             PRAGMA foreign_keys = OFF;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;"
        ))
        .await?;

    struct SchemaEntry {
        kind: String,
        name: String,
        sql: String,
    }
    let mut schema_rows = source_conn
        .query(
            "SELECT type, name, sql FROM sqlite_master
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'",
            (),
        )
        .await?;
    let mut schema = Vec::new();
    while let Some(row) = schema_rows.next().await? {
        schema.push(SchemaEntry {
            kind: row.get(0)?,
            name: row.get(1)?,
            sql: row.get(2)?,
        });
    }
    drop(schema_rows);

    let tables: Vec<&SchemaEntry> = schema
        .iter()
        .filter(|entry| entry.kind == "table")
        .collect();
    for entry in &tables {
        target_conn.execute(&entry.sql, ()).await.map_err(|error| {
            anyhow::anyhow!(
                "failed to recreate table `{}` in encrypted database: {error}",
                entry.name
            )
        })?;
    }

    let mut expected_counts = Vec::with_capacity(tables.len());
    {
        let transaction = target_conn.transaction().await?;
        for entry in &tables {
            let quoted_table = quote_sqlite_identifier(&entry.name);
            let mut rows = source_conn
                .query(&format!("SELECT * FROM {quoted_table}"), ())
                .await?;
            let columns = rows.column_names();
            if columns.is_empty() {
                continue;
            }
            let quoted_columns = columns
                .iter()
                .map(|column| quote_sqlite_identifier(column))
                .collect::<Vec<_>>()
                .join(", ");
            let placeholders = std::iter::repeat_n("?", columns.len())
                .collect::<Vec<_>>()
                .join(", ");
            let insert_sql =
                format!("INSERT INTO {quoted_table} ({quoted_columns}) VALUES ({placeholders})");
            let mut count = 0_u64;
            while let Some(row) = rows.next().await? {
                let mut values = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    values.push(row.get_value(index)?);
                }
                transaction
                    .execute(&insert_sql, values)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "failed to copy row into table `{}` in encrypted database: {error}",
                            entry.name
                        )
                    })?;
                count += 1;
            }
            drop(rows);
            expected_counts.push((entry.name.clone(), count));
        }
        transaction.commit().await?;
    }

    for entry in schema.iter().filter(|entry| entry.kind == "index") {
        target_conn.execute(&entry.sql, ()).await.map_err(|error| {
            anyhow::anyhow!(
                "failed to recreate index `{}` in encrypted database: {error}",
                entry.name
            )
        })?;
    }
    for entry in schema.iter().filter(|entry| entry.kind == "view") {
        target_conn.execute(&entry.sql, ()).await.map_err(|error| {
            anyhow::anyhow!(
                "failed to recreate view `{}` in encrypted database: {error}",
                entry.name
            )
        })?;
    }
    for entry in schema.iter().filter(|entry| entry.kind == "trigger") {
        target_conn.execute(&entry.sql, ()).await.map_err(|error| {
            anyhow::anyhow!(
                "failed to recreate trigger `{}` in encrypted database: {error}",
                entry.name
            )
        })?;
    }

    copy_sqlite_sequence(&source_conn, &target_conn).await;

    for (table, expected) in &expected_counts {
        let actual = query_table_row_count(&target_conn, table).await?;
        if u64::try_from(actual).unwrap_or(u64::MAX) != *expected {
            return Err(anyhow::anyhow!(
                "row count mismatch for table `{table}` after encryption migration"
            ));
        }
    }

    validate_foreign_keys(&target_conn).await.map_err(|error| {
        anyhow::anyhow!("encrypted database copy failed foreign key validation: {error}")
    })?;
    let mut integrity = target_conn.query("PRAGMA integrity_check", ()).await?;
    let integrity_status = integrity
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?;
    drop(integrity);
    if !matches!(integrity_status.as_deref(), Some(status) if status.eq_ignore_ascii_case("ok")) {
        return Err(anyhow::anyhow!(
            "encrypted database copy failed integrity_check: {}",
            integrity_status.as_deref().unwrap_or("no result")
        ));
    }
    let mut checkpoint = target_conn
        .query("PRAGMA wal_checkpoint(TRUNCATE);", ())
        .await?;
    while checkpoint.next().await?.is_some() {}
    drop(checkpoint);
    drop(target_conn);
    drop(target_db);
    drop(source_conn);
    drop(source_db);
    remove_database_sidecar_files(target_path);
    restrict_database_file_permissions(target_path);
    Ok(())
}

async fn validate_encrypted_database(database_path: &Path, key_hex: &str) -> anyhow::Result<()> {
    if database_file_state(database_path) != DatabaseFileState::Encrypted {
        return Err(anyhow::anyhow!(
            "encrypted database migration did not produce an encrypted file header"
        ));
    }
    let db = open_encrypted_database(database_path, key_hex).await?;
    let conn = db.connect()?;
    conn.execute_batch(&format!("PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};"))
        .await?;
    let mut integrity = conn.query("PRAGMA integrity_check", ()).await?;
    let status = integrity
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?;
    drop(integrity);
    drop(conn);
    drop(db);
    if !matches!(status.as_deref(), Some(status) if status.eq_ignore_ascii_case("ok")) {
        return Err(anyhow::anyhow!(
            "encrypted database failed integrity_check after reopening"
        ));
    }
    Ok(())
}

fn restore_safety_backup(backup_path: &Path, database_path: &Path) -> anyhow::Result<()> {
    let parent = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = database_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("stremio.db");
    let temporary = parent.join(format!(
        ".{name}.rollback-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = MigrationTempGuard::new(temporary.clone());
    fs::copy(backup_path, &temporary)?;
    restrict_database_file_permissions(&temporary);
    crate::backup::atomic_replace_database(&temporary, database_path)
        .map_err(|error| anyhow::anyhow!("failed to restore plaintext safety backup: {error}"))?;
    guard.disarm();
    Ok(())
}

async fn migrate_plaintext_database(
    database_path: &Path,
    store: &dyn CredentialStore,
) -> anyhow::Result<(Database, Zeroizing<String>)> {
    let key = load_or_create_database_key(store).await?;
    checkpoint_plaintext_database(database_path).await?;
    let backup = create_encryption_migration_backup(database_path)?;
    let mut backup_guard = SafetyBackupGuard::new(&backup);

    let temporary = migration_temp_path(database_path);
    let mut temporary_guard = MigrationTempGuard::new(temporary.clone());
    copy_plaintext_to_encrypted_database(database_path, &temporary, &key).await?;
    validate_encrypted_database(&temporary, &key).await?;
    crate::backup::atomic_replace_database(&temporary, database_path).map_err(|error| {
        anyhow::anyhow!("failed to replace plaintext database with encrypted database: {error}")
    })?;
    temporary_guard.disarm();

    match open_encrypted_database(database_path, &key).await {
        Ok(db) => {
            cleanup_legacy_plaintext_backups(database_path);
            Ok((db, key))
        }
        Err(error) => {
            tracing::error!(
                %error,
                path = %database_path.display(),
                "encrypted database failed to reopen after migration; rolling back to plaintext safety backup"
            );
            match restore_safety_backup(&backup.file, database_path) {
                Ok(()) => Err(anyhow::anyhow!(
                    "encrypted database could not be reopened after migration: {error}"
                )),
                Err(rollback_error) => {
                    // Keep the safety copy for manual recovery only when the
                    // automatic rollback itself failed.
                    backup_guard.keep();
                    Err(anyhow::anyhow!(
                        "encrypted database could not be reopened after migration ({error}) and rollback from safety backup failed ({rollback_error})"
                    ))
                }
            }
        }
    }
}

#[tracing::instrument(skip(database_path))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn init_db(database_path: &Path) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    create_pre_migration_backup(database_path)?;
    let db_path = database_path.to_string_lossy().into_owned();
    let credential_store = credential_store::PlatformCredentialStore::default();
    let (db, encryption_key) = open_or_migrate_database(database_path, &credential_store).await?;
    let encrypted = encryption_key.is_some();
    set_active_database_key(encryption_key);
    tracing::info!(path = %db_path, encrypted, "Initializing Turso local database...");

    let mut conn = db.connect()?;
    conn.execute_batch(&format!("PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};"))
        .await?;

    // `journal_mode` returns the selected mode, so it must use the query path;
    // Turso's no-row executor rejects it with "unexpected row during execution".
    // Keep the remaining no-row pragmas and schema in one batch, and keep all
    // of this work after the first window is already being serviced.
    let mut journal_mode_rows = conn.query("PRAGMA journal_mode = WAL", ()).await?;
    let journal_mode = journal_mode_rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?;
    if !matches!(journal_mode.as_deref(), Some(mode) if mode.eq_ignore_ascii_case("wal")) {
        tracing::warn!(
            journal_mode = journal_mode.as_deref().unwrap_or("unknown"),
            "database did not enable WAL journal mode"
        );
    }
    drop(journal_mode_rows);

    conn.execute_batch(
        "
        PRAGMA synchronous = NORMAL;
        PRAGMA secure_delete = ON;
        PRAGMA foreign_keys = ON;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -10000;

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp INTEGER NOT NULL,
            level TEXT NOT NULL,
            message TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS core_storage (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS http_cache (
            cache_key TEXT PRIMARY KEY,
            resource_kind TEXT NOT NULL,
            status INTEGER NOT NULL,
            body BLOB NOT NULL,
            etag TEXT,
            last_modified TEXT,
            stored_at INTEGER NOT NULL,
            validated_at INTEGER NOT NULL,
            accessed_at INTEGER NOT NULL,
            size_bytes INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS http_cache_accessed_idx
            ON http_cache(accessed_at);
        CREATE INDEX IF NOT EXISTS http_cache_validated_idx
            ON http_cache(validated_at);
        ",
    )
    .await?;

    run_migrations(&mut conn).await?;
    normalize_profiles(&mut conn).await?;
    mark_profile_migration_initialized(database_path)?;
    drop(conn);

    let pool = ConnectionPool::new(db.clone(), configured_pool_size()).await?;
    let core_database = db.clone();
    DB.set(Mutex::new(Some(db)))
        .map_err(|_| anyhow::anyhow!("DB already initialized"))?;
    *lock_slot(DB_POOL.get_or_init(|| Mutex::new(None))) = Some(pool);
    if let Err(error) = core_env::install_database(core_database) {
        tracing::debug!(%error, "core storage database was initialized before app storage");
    }

    tracing::info!(
        elapsed_ms = start.elapsed().as_millis(),
        "Turso database schemas created/verified and optimizations applied"
    );

    tokio::spawn(async {
        // Keep cleanup I/O out of the cold-start and first-frame window.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(error) = run_startup_maintenance().await {
            tracing::warn!(%error, "deferred database maintenance failed");
        }
    });

    Ok(())
}

/// Creates the application schema in a fresh restore target database and
/// clears migration-seeded rows so the backup payload can be imported without
/// touching the live database.
pub(crate) async fn initialize_schema_for_restore(
    conn: &mut Connection,
    clear_tables: &[&str],
) -> anyhow::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA secure_delete = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8000;

         CREATE TABLE IF NOT EXISTS settings (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS logs (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp INTEGER NOT NULL,
             level TEXT NOT NULL,
             message TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS core_storage (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS http_cache (
             cache_key TEXT PRIMARY KEY,
             resource_kind TEXT NOT NULL,
             status INTEGER NOT NULL,
             body BLOB NOT NULL,
             etag TEXT,
             last_modified TEXT,
             stored_at INTEGER NOT NULL,
             validated_at INTEGER NOT NULL,
             accessed_at INTEGER NOT NULL,
             size_bytes INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS http_cache_accessed_idx
             ON http_cache(accessed_at);
         CREATE INDEX IF NOT EXISTS http_cache_validated_idx
             ON http_cache(validated_at);"
    ))
    .await?;
    run_migrations(conn).await?;
    for table in clear_tables {
        if !EXPORTABLE_RESTORE_TABLES.contains(table) {
            return Err(anyhow::anyhow!("unknown restore table `{table}`"));
        }
        conn.execute(&format!("DELETE FROM {table}"), ()).await?;
    }
    Ok(())
}

const EXPORTABLE_RESTORE_TABLES: &[&str] = &[
    "local_profiles",
    "app_state",
    "profile_settings",
    "profile_core_storage",
    "profile_integrations",
    "download_jobs",
    "local_roots",
    "local_media_items",
];

fn mark_profile_migration_initialized(database_path: &Path) -> anyhow::Result<()> {
    let Some(parent) = database_path.parent() else {
        return Ok(());
    };
    let marker = parent.join(".profile-migration-v1-backup-complete");
    if !marker.exists() {
        fs::write(marker, b"fresh-install")?;
    }
    Ok(())
}

fn create_pre_migration_backup(database_path: &Path) -> anyhow::Result<Option<PathBuf>> {
    if !database_path.is_file() {
        return Ok(None);
    }
    let parent = database_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("database path has no parent"))?;
    let marker = parent.join(".profile-migration-v1-backup-complete");
    if marker.exists() {
        return Ok(None);
    }

    let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup_directory = parent.join("database-backups").join(timestamp.to_string());
    fs::create_dir_all(&backup_directory)?;
    let filename = database_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("database path has no filename"))?;
    let backup_path = backup_directory.join(filename);
    fs::copy(database_path, &backup_path)?;

    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", database_path.display()));
        if sidecar.is_file()
            && let Some(sidecar_name) = sidecar.file_name()
        {
            fs::copy(&sidecar, backup_directory.join(sidecar_name))?;
        }
    }
    fs::write(&marker, backup_path.to_string_lossy().as_bytes())?;
    tracing::info!(path = %backup_path.display(), "created pre-migration database backup");
    Ok(Some(backup_path))
}

const AUTH_VAULT_SENTINEL: &str = "__STREMIO_NATIVE_OS_VAULT__";

fn redact_profile_auth_json(raw: &str) -> Option<String> {
    let mut profile: serde_json::Value = serde_json::from_str(raw).ok()?;
    let key = profile.get_mut("auth")?.as_object_mut()?.get_mut("key")?;
    if key.is_null() || key.as_str() == Some(AUTH_VAULT_SENTINEL) {
        return None;
    }
    *key = serde_json::Value::String(AUTH_VAULT_SENTINEL.to_owned());
    serde_json::to_string(&profile).ok()
}

fn overwrite_and_remove_file(path: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = fs::metadata(path)
        && metadata.is_file()
        && metadata.len() > 0
        && let Ok(mut file) = fs::OpenOptions::new().write(true).open(path)
    {
        let zeros = [0_u8; 64 * 1024];
        let mut remaining = metadata.len();
        while remaining > 0 {
            let chunk = remaining.min(zeros.len() as u64) as usize;
            if file.write_all(&zeros[..chunk]).is_err() {
                break;
            }
            remaining -= chunk as u64;
        }
        let _ = file.sync_all();
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_internal_plaintext_snapshot(path: &Path) -> anyhow::Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = database_sidecar_path(path, suffix);
        if sidecar.is_file() {
            overwrite_and_remove_file(&sidecar)?;
        }
    }
    overwrite_and_remove_file(path)?;
    Ok(())
}

/// Removes only automatic internal raw SQLite snapshots under
/// `database-backups/`. User-requested backup ZIPs live under `backups/` and
/// are never touched by this cleanup.
fn cleanup_internal_plaintext_backups(backups_root: &Path) -> anyhow::Result<usize> {
    if !backups_root.is_dir() {
        return Ok(0);
    }
    let mut stack = vec![backups_root.to_path_buf()];
    let mut directories = Vec::new();
    let mut removed = 0;
    while let Some(directory) = stack.pop() {
        for entry in fs::read_dir(&directory)?.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                directories.push(path.clone());
                stack.push(path);
            } else if file_type.is_file()
                && path.extension().and_then(|ext| ext.to_str()) == Some("db")
                && database_file_state(&path) == DatabaseFileState::Plaintext
            {
                match remove_internal_plaintext_snapshot(&path) {
                    Ok(()) => {
                        removed += 1;
                        tracing::info!(
                            path = %path.display(),
                            "removed internal plaintext database backup after encryption"
                        );
                    }
                    Err(error) => tracing::warn!(
                        %error,
                        path = %path.display(),
                        "could not remove internal plaintext database backup after encryption"
                    ),
                }
            }
        }
    }
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        if fs::read_dir(&directory)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir(&directory);
        }
    }
    Ok(removed)
}

fn cleanup_legacy_plaintext_backups(database_path: &Path) {
    let parent = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = parent.join("database-backups");
    match cleanup_internal_plaintext_backups(&root) {
        Ok(0) => {}
        Ok(count) => tracing::info!(
            count,
            path = %root.display(),
            "removed internal plaintext database snapshots after encryption"
        ),
        Err(error) => tracing::warn!(
            %error,
            path = %root.display(),
            "could not remove legacy internal plaintext database snapshots"
        ),
    }
}

/// Pre-migration snapshots are raw SQLite copies, so legacy plaintext Stremio
/// tokens could otherwise survive on disk after the live database has been
/// migrated to the OS vault. When the live database is encrypted, remove
/// remaining internal plaintext snapshots under `database-backups/` (user
/// backup ZIPs under `backups/` are untouched). While the live database is
/// plaintext, rewrite known snapshots in place to hold only the vault sentinel
/// and clear legacy PIN hashes. Safe to run repeatedly.
pub async fn sanitize_pre_migration_backups() -> anyhow::Result<usize> {
    let paths = crate::paths::get();
    let root = paths.root().join("database-backups");
    if !root.is_dir() {
        return Ok(0);
    }
    if database_file_state(paths.database()) == DatabaseFileState::Encrypted {
        let removed = cleanup_internal_plaintext_backups(&root)?;
        if removed > 0 {
            tracing::info!(
                count = removed,
                path = %root.display(),
                "removed internal plaintext database backups for encrypted database"
            );
        }
        return Ok(0);
    }
    let mut sanitized = 0;
    for directory in fs::read_dir(&root)?.flatten() {
        let directory = directory.path();
        if !directory.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&directory)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("db") {
                continue;
            }
            match sanitize_backup_database(&path).await {
                Ok(true) => sanitized += 1,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    %error,
                    path = %path.display(),
                    "could not sanitize pre-migration database backup"
                ),
            }
        }
    }
    Ok(sanitized)
}

async fn sanitize_backup_database(path: &Path) -> anyhow::Result<bool> {
    let db = Builder::new_local(path.to_string_lossy().as_ref())
        .build()
        .await?;
    let conn = db.connect()?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;").await;
    let mut changed = false;

    let mut updates = Vec::new();
    if let Ok(mut rows) = conn
        .query(
            "SELECT profile_id, value FROM profile_core_storage WHERE key = 'profile'",
            (),
        )
        .await
    {
        while let Some(row) = rows.next().await? {
            let profile_id: String = row.get(0)?;
            let raw: String = row.get(1)?;
            if let Some(redacted) = redact_profile_auth_json(&raw) {
                updates.push((profile_id, redacted));
            }
        }
    }
    for (profile_id, redacted) in updates {
        conn.execute(
            "UPDATE profile_core_storage SET value = ? WHERE profile_id = ? AND key = 'profile'",
            (redacted, profile_id),
        )
        .await?;
        changed = true;
    }

    let mut legacy_update = None;
    if let Ok(mut rows) = conn
        .query("SELECT value FROM core_storage WHERE key = 'profile'", ())
        .await
        && let Some(row) = rows.next().await?
    {
        let raw: String = row.get(0)?;
        legacy_update = redact_profile_auth_json(&raw);
    }
    if let Some(redacted) = legacy_update {
        conn.execute(
            "UPDATE core_storage SET value = ? WHERE key = 'profile'",
            [redacted],
        )
        .await?;
        changed = true;
    }

    if let Ok(cleared) = conn
        .execute(
            "UPDATE local_profiles SET pin_hash = NULL WHERE pin_hash IS NOT NULL",
            (),
        )
        .await
        && cleared > 0
    {
        changed = true;
    }
    if let Ok(mut rows) = conn.query("PRAGMA wal_checkpoint(TRUNCATE);", ()).await {
        while rows.next().await.ok().flatten().is_some() {}
    }

    // Turso 0.7 silently ignores SQLite's `PRAGMA secure_delete`, so an in-place
    // UPDATE can leave the old plaintext token in freed pages. Rebuild the
    // sanitized snapshot into a fresh compacted database and swap it in; if
    // compaction is unsupported, keep the in-place redacted copy as fallback.
    let mut compacted = None;
    if changed {
        let temporary =
            path.with_extension(format!("sanitize-{}.tmp", uuid::Uuid::new_v4().simple()));
        let escaped = temporary.to_string_lossy().replace('\'', "''");
        match conn.execute(&format!("VACUUM INTO '{escaped}'"), ()).await {
            Ok(_) => compacted = Some(temporary),
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "could not compact sanitized database backup; keeping redacted copy"
                );
                for suffix in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{suffix}", temporary.display()));
                }
            }
        }
    }

    drop(conn);
    drop(db);
    if let Some(temporary) = compacted {
        match fs::rename(&temporary, path) {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "could not replace database backup with compacted sanitized copy"
                );
                let _ = fs::remove_file(&temporary);
            }
        }
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", temporary.display()));
            if sidecar.is_file() {
                let _ = fs::remove_file(sidecar);
            }
        }
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
        if sidecar.is_file() {
            let _ = fs::remove_file(sidecar);
        }
    }
    Ok(changed)
}

async fn run_migrations(conn: &mut Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
        );",
    )
    .await?;
    let mut rows = conn
        .query(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            (),
        )
        .await?;
    let current_version = rows
        .next()
        .await?
        .map(|row| row.get::<i64>(0))
        .transpose()?
        .unwrap_or_default();
    drop(rows);
    if current_version > LATEST_SCHEMA_VERSION {
        // Newer builds can add purely additive tables (e.g. schema v3's
        // `download_resume_metadata`). Keep those tables and the version row
        // untouched and proceed as long as every core table we read/write is
        // still present.
        verify_required_core_tables(conn, current_version).await?;
        tracing::warn!(
            current_version,
            supported_version = LATEST_SCHEMA_VERSION,
            "database schema version is newer than this build; preserving unknown schema objects and continuing"
        );
        return Ok(());
    }

    for version in (current_version + 1)..=LATEST_SCHEMA_VERSION {
        let transaction = conn.transaction().await?;
        match version {
            1 => migrate_profiles(&transaction).await?,
            2 => migrate_downloads_and_local_media(&transaction).await?,
            3 => migrate_download_resume_metadata(&transaction).await?,
            unsupported => {
                return Err(anyhow::anyhow!(
                    "no database migration is registered for version {unsupported}"
                ));
            }
        }
        transaction
            .execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
                (version, chrono::Utc::now().timestamp()),
            )
            .await?;
        transaction.commit().await?;
        tracing::info!(version, "database migration applied");
    }
    Ok(())
}

const REQUIRED_CORE_TABLES: &[&str] = &[
    "local_profiles",
    "profile_settings",
    "profile_core_storage",
    "profile_integrations",
    "app_state",
    "download_jobs",
    "download_resume_metadata",
    "local_roots",
    "local_media_items",
];

async fn verify_required_core_tables(
    conn: &Connection,
    current_version: i64,
) -> anyhow::Result<()> {
    let mut rows = conn
        .query("SELECT name FROM sqlite_master WHERE type = 'table'", ())
        .await?;
    let mut present = std::collections::HashSet::new();
    while let Some(row) = rows.next().await? {
        present.insert(row.get::<String>(0)?);
    }
    for table in REQUIRED_CORE_TABLES {
        if !present.contains(*table) {
            return Err(anyhow::anyhow!(
                "database schema version {current_version} is newer than supported version {LATEST_SCHEMA_VERSION} and is missing required table `{table}`"
            ));
        }
    }
    Ok(())
}

async fn migrate_downloads_and_local_media(
    transaction: &turso::transaction::Transaction<'_>,
) -> anyhow::Result<()> {
    transaction
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS download_jobs (
                id TEXT PRIMARY KEY,
                profile_id TEXT NOT NULL REFERENCES local_profiles(id) ON DELETE CASCADE,
                title TEXT NOT NULL,
                filename TEXT NOT NULL,
                destination TEXT NOT NULL,
                state TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                credential_ref TEXT NOT NULL,
                bytes_downloaded INTEGER NOT NULL DEFAULT 0,
                bytes_total INTEGER,
                error_code TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                completed_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS download_jobs_profile_state
                ON download_jobs(profile_id, state, created_at);
            CREATE TABLE IF NOT EXISTS local_roots (
                id TEXT PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                enabled INTEGER NOT NULL DEFAULT 1,
                recursive INTEGER NOT NULL DEFAULT 1,
                last_scan_at INTEGER,
                last_error TEXT
            );
            CREATE TABLE IF NOT EXISTS local_media_items (
                id TEXT PRIMARY KEY,
                root_id TEXT NOT NULL REFERENCES local_roots(id) ON DELETE CASCADE,
                path TEXT NOT NULL UNIQUE,
                size_bytes INTEGER NOT NULL,
                modified_at INTEGER NOT NULL,
                fingerprint TEXT NOT NULL,
                media_type TEXT NOT NULL,
                title TEXT NOT NULL,
                season INTEGER,
                episode INTEGER,
                metadata_json TEXT NOT NULL DEFAULT '{}'
            );
            CREATE INDEX IF NOT EXISTS local_media_fingerprint
                ON local_media_items(fingerprint);",
        )
        .await?;
    Ok(())
}

async fn migrate_download_resume_metadata(
    transaction: &turso::transaction::Transaction<'_>,
) -> anyhow::Result<()> {
    transaction
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS download_resume_metadata (
                job_id TEXT PRIMARY KEY REFERENCES download_jobs(id) ON DELETE CASCADE,
                metadata TEXT NOT NULL
            );",
        )
        .await?;
    Ok(())
}

async fn normalize_profiles(conn: &mut Connection) -> anyhow::Result<()> {
    // Runs on every startup so upgraded databases pick up the UI cleanup
    // without waiting for a schema version bump.
    conn.execute_batch(
        "UPDATE local_profiles SET avatar = '00016-00008'
             WHERE avatar IS NULL OR TRIM(avatar) = '';
         UPDATE local_profiles SET pin_hash = NULL WHERE pin_hash IS NOT NULL;
         UPDATE local_profiles SET role = 'standard' WHERE role = 'kids';",
    )
    .await?;
    Ok(())
}

async fn migrate_profiles(transaction: &turso::transaction::Transaction<'_>) -> anyhow::Result<()> {
    transaction
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS local_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                avatar TEXT,
                role TEXT NOT NULL CHECK(role IN ('owner', 'standard', 'kids')),
                pin_hash TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS app_state (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS profile_settings (
                profile_id TEXT NOT NULL REFERENCES local_profiles(id) ON DELETE CASCADE,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY(profile_id, key)
            );
            CREATE TABLE IF NOT EXISTS profile_core_storage (
                profile_id TEXT NOT NULL REFERENCES local_profiles(id) ON DELETE CASCADE,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY(profile_id, key)
            );
            CREATE TABLE IF NOT EXISTS profile_integrations (
                profile_id TEXT NOT NULL REFERENCES local_profiles(id) ON DELETE CASCADE,
                provider TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 0,
                credential_ref TEXT,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                PRIMARY KEY(profile_id, provider)
            );",
        )
        .await?;

    // Give legacy profiles (and fresh installs) the friendly default avatar.
    transaction
        .execute(
            "UPDATE local_profiles SET avatar = '00016-00008' WHERE avatar IS NULL OR TRIM(avatar) = ''",
            (),
        )
        .await?;
    // PINs and parental roles were removed; normalise existing rows.
    transaction
        .execute(
            "UPDATE local_profiles SET pin_hash = NULL WHERE pin_hash IS NOT NULL",
            (),
        )
        .await?;
    transaction
        .execute(
            "UPDATE local_profiles SET role = 'standard' WHERE role = 'kids'",
            (),
        )
        .await?;

    let mut rows = transaction
        .query(
            "SELECT id FROM local_profiles ORDER BY created_at LIMIT 1",
            (),
        )
        .await?;
    let existing_profile = rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?;
    drop(rows);
    if existing_profile.is_some() {
        return Ok(());
    }

    let profile_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    transaction
        .execute(
            "INSERT INTO local_profiles(id, name, avatar, role, created_at, updated_at)
             VALUES (?, 'Owner', '00016-00008', 'owner', ?, ?)",
            (profile_id.clone(), now, now),
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO app_state(key, value) VALUES ('active_profile_id', ?)",
            [profile_id.clone()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO profile_settings(profile_id, key, value)
             SELECT ?, key, value FROM settings",
            [profile_id.clone()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO profile_core_storage(profile_id, key, value)
             SELECT ?, key, value FROM core_storage",
            [profile_id],
        )
        .await?;
    Ok(())
}

async fn run_startup_maintenance() -> anyhow::Result<()> {
    let conn = get_conn().await?;
    // The active image pipeline uses the bounded memory and filesystem caches.
    conn.execute("DROP TABLE IF EXISTS image_cache", ()).await?;
    prune_logs(&conn).await?;
    drop(conn);
    core_env::maintain_http_cache()
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    insert_log("INFO", "Embedded Turso database initialized successfully.").await
}

/// Leases a connection from the bounded Turso connection pool. Independent
/// reads/writes can run concurrently; the guard returns the connection when
/// dropped.
pub async fn get_conn() -> anyhow::Result<PooledConnection> {
    let pool = lock_slot(DB_POOL.get_or_init(|| Mutex::new(None))).clone();
    let pool = pool.ok_or_else(|| anyhow::anyhow!("DB not initialized"))?;
    pool.acquire().await
}

fn lock_slot<T>(slot: &Mutex<Option<T>>) -> MutexGuard<'_, Option<T>> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// === Settings Helpers ===

#[tracing::instrument(skip(key))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn get_setting(key: &str) -> anyhow::Result<Option<String>> {
    let start = std::time::Instant::now();
    let conn = get_conn().await?;
    let mut rows = conn
        .query("SELECT value FROM settings WHERE key = ?", [key])
        .await?;
    let res = if let Some(row) = rows.next().await? {
        let val: String = row.get(0)?;
        Ok(Some(val))
    } else {
        Ok(None)
    };
    tracing::info!(
        key = %key,
        elapsed_ms = start.elapsed().as_millis(),
        success = res.is_ok(),
        found = res.as_ref().map(|opt| opt.is_some()).unwrap_or(false),
        "DB: get_setting"
    );
    res
}

#[tracing::instrument(skip(keys))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn get_settings(keys: &[&str]) -> anyhow::Result<HashMap<String, String>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let conn = get_conn().await?;
    let placeholders = std::iter::repeat_n("?", keys.len())
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!("SELECT key, value FROM settings WHERE key IN ({placeholders})");
    let mut rows = conn.query(&query, keys.to_vec()).await?;
    let mut settings = HashMap::with_capacity(keys.len());
    while let Some(row) = rows.next().await? {
        settings.insert(row.get(0)?, row.get(1)?);
    }
    Ok(settings)
}

#[tracing::instrument(skip(key, value))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn set_setting(key: &str, value: &str) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    let conn = get_conn().await?;
    let res = conn
        .execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)",
            [key, value],
        )
        .await;
    tracing::info!(
        key = %key,
        elapsed_ms = start.elapsed().as_millis(),
        success = res.is_ok(),
        "DB: set_setting"
    );
    res.map(|_| ()).map_err(Into::into)
}

#[tracing::instrument(skip(values))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn set_settings(values: &[(&str, &str)]) -> anyhow::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    let mut conn = get_conn().await?;
    let transaction = conn.transaction().await?;
    for &(key, value) in values {
        transaction
            .execute(
                "INSERT INTO settings (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                (key, value),
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

// === Logs Helpers ===

#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn insert_log(level: &str, message: &str) -> anyhow::Result<()> {
    let conn = get_conn().await?;
    let now = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO logs (timestamp, level, message) VALUES (?, ?, ?)",
        (now, level.to_owned(), message.to_owned()),
    )
    .await?;
    drop(conn);
    let previous_insert_count = LOG_INSERTS_SINCE_CLEANUP.fetch_add(1, Ordering::Relaxed);
    if previous_insert_count % LOG_CLEANUP_INTERVAL == LOG_CLEANUP_INTERVAL - 1 {
        static LOG_PRUNE_IN_FLIGHT: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if LOG_PRUNE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // Retention maintenance is best-effort and single-flight so large
            // DELETEs never pile up across concurrent log writes.
            tokio::spawn(async move {
                let result = async {
                    let conn = get_conn().await?;
                    prune_logs(&conn).await
                }
                .await;
                LOG_PRUNE_IN_FLIGHT.store(false, Ordering::Release);
                if let Err(error) = result {
                    tracing::warn!(%error, "background log retention maintenance failed");
                }
            });
        }
    }
    Ok(())
}

async fn prune_logs(conn: &Connection) -> anyhow::Result<()> {
    conn.execute(
        "DELETE FROM logs
         WHERE id < COALESCE(
             (SELECT id FROM logs ORDER BY id DESC LIMIT 1 OFFSET ?),
             -1
         )",
        [MAX_LOG_ROWS - 1],
    )
    .await?;
    Ok(())
}

#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn get_logs(limit: usize) -> anyhow::Result<Vec<String>> {
    let conn = get_conn().await?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut rows = conn
        .query(
            "SELECT timestamp, level, message FROM logs ORDER BY id DESC LIMIT ?",
            [limit],
        )
        .await?;

    let mut entries = Vec::new();
    while let Some(row) = rows.next().await? {
        let ts: i64 = row.get(0)?;
        let level: String = row.get(1)?;
        let msg: String = row.get(2)?;

        let time_str = chrono::DateTime::from_timestamp(ts, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();

        entries.push(format!("[{}] [{}] {}", time_str, level, msg));
    }
    Ok(entries)
}

pub fn is_initialized() -> bool {
    DB.get().is_some_and(|slot| {
        slot.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    })
}

/// Stops new app database work, performs a bounded WAL checkpoint, and releases
/// the database handles retained by the app and core storage environment.
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn close_and_checkpoint_db() {
    // Stop core storage first and drain its bounded connections so no
    // detached catalog/cache write can race the final WAL checkpoint.
    tracing::info!("shutdown: draining core storage connections");
    core_env::shutdown_database().await;
    tracing::info!("shutdown: core storage connections drained");
    let pool = lock_slot(DB_POOL.get_or_init(|| Mutex::new(None))).take();
    let connection = if let Some(pool) = pool {
        match tokio::time::timeout(std::time::Duration::from_secs(5), pool.close()).await {
            Ok(connection) => connection,
            Err(_) => {
                tracing::warn!(
                    "database pool did not close within 5s during shutdown; continuing cleanup"
                );
                None
            }
        }
    } else {
        None
    };

    if let Some(conn) = connection {
        tracing::info!("checkpointing the database WAL before shutdown");
        match tokio::time::timeout(SHUTDOWN_CHECKPOINT_TIMEOUT, checkpoint_wal(&conn)).await {
            Ok(Ok((0, log_frames, checkpointed_frames))) => tracing::info!(
                log_frames,
                checkpointed_frames,
                "database WAL checkpoint completed"
            ),
            Ok(Ok((busy, log_frames, checkpointed_frames))) => tracing::warn!(
                busy,
                log_frames,
                checkpointed_frames,
                "database WAL checkpoint remained busy during shutdown"
            ),
            Ok(Err(error)) => {
                tracing::warn!(%error, "database WAL checkpoint failed during shutdown");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = SHUTDOWN_CHECKPOINT_TIMEOUT.as_millis(),
                    "database WAL checkpoint timed out during shutdown"
                );
            }
        }
        drop(conn);
    }

    if let Some(database) = DB.get().and_then(|slot| lock_slot(slot).take()) {
        tracing::info!("shutdown: dropping app database handle");
        drop(database);
        tracing::info!("shutdown: app database dropped");
    }
    tracing::info!("shutdown: database cleanup complete");
}

/// Reopens the live database after a failed restore attempt that already
/// quiesced the app and core-storage handles. The on-disk database is intact
/// in that failure mode, so rebuilding the handle and pool lets the session
/// continue without forcing a restart.
async fn open_database_and_pool(
    database_path: &Path,
    store: &dyn CredentialStore,
) -> anyhow::Result<(
    Database,
    Option<Zeroizing<String>>,
    std::sync::Arc<ConnectionPool>,
)> {
    // Never synthesize an empty replacement for a missing live database
    // during recovery; the caller must surface the failure instead.
    if database_file_state(database_path) == DatabaseFileState::Missing {
        return Err(anyhow::anyhow!(
            "cannot reopen missing local database at {}",
            database_path.display()
        ));
    }
    let (db, encryption_key) = open_or_migrate_database(database_path, store).await?;
    let pool = ConnectionPool::new(db.clone(), configured_pool_size()).await?;
    Ok((db, encryption_key, pool))
}

pub async fn reopen_database_after_restore_failure() -> anyhow::Result<()> {
    if is_initialized() {
        return Ok(());
    }
    let database_path = crate::paths::get().database().to_path_buf();
    let credential_store = credential_store::PlatformCredentialStore::default();
    let (db, encryption_key, pool) =
        open_database_and_pool(&database_path, &credential_store).await?;
    set_active_database_key(encryption_key);
    *lock_slot(DB.get_or_init(|| Mutex::new(None))) = Some(db.clone());
    *lock_slot(DB_POOL.get_or_init(|| Mutex::new(None))) = Some(pool);
    core_env::reactivate_database(db);
    tracing::info!(
        path = %database_path.display(),
        "reopened local database after failed restore"
    );
    Ok(())
}

async fn checkpoint_wal(conn: &Connection) -> anyhow::Result<(i64, i64, i64)> {
    let mut rows = conn.query("PRAGMA wal_checkpoint(TRUNCATE);", ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow::anyhow!("WAL checkpoint returned no status row"))?;
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn memory_connection() -> Connection {
        Builder::new_local(":memory:")
            .build()
            .await
            .expect("build in-memory database")
            .connect()
            .expect("connect to in-memory database")
    }

    #[tokio::test]
    async fn checkpoint_wal_consumes_the_status_row() {
        let conn = memory_connection().await;

        let (busy, _, _) = checkpoint_wal(&conn).await.expect("checkpoint WAL");

        assert_eq!(busy, 0);
    }

    #[tokio::test]
    async fn foreign_key_validation_detects_orphans_and_accepts_valid_rows() {
        let conn = memory_connection().await;
        conn.execute_batch(
            "CREATE TABLE parent (id TEXT PRIMARY KEY);
             CREATE TABLE child (
                 id TEXT PRIMARY KEY,
                 parent_id TEXT NOT NULL REFERENCES parent(id)
             );
             INSERT INTO child(id, parent_id) VALUES ('orphan', 'missing-parent');",
        )
        .await
        .expect("seed orphan row");
        let error = validate_foreign_keys(&conn)
            .await
            .expect_err("orphan foreign key must be rejected");
        assert!(error.to_string().contains("foreign key"));

        conn.execute_batch(
            "INSERT INTO parent(id) VALUES ('missing-parent');
             INSERT INTO child(id, parent_id) VALUES ('valid', 'missing-parent');",
        )
        .await
        .expect("insert referenced parent");
        validate_foreign_keys(&conn)
            .await
            .expect("valid foreign keys must pass");
    }

    #[tokio::test]
    async fn startup_normalization_clears_pins_roles_and_missing_avatars() {
        let mut conn = memory_connection().await;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS core_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .await
        .expect("create base tables");
        run_migrations(&mut conn).await.expect("run migrations");
        conn.execute_batch(
            "INSERT INTO local_profiles(id, name, avatar, role, pin_hash, created_at, updated_at)
             VALUES ('owner', 'Owner', NULL, 'owner', 'legacy-pin', 1, 1);
             INSERT INTO local_profiles(id, name, avatar, role, pin_hash, created_at, updated_at)
             VALUES ('kid', 'Kid', '', 'kids', 'kid-pin', 1, 1);
             INSERT INTO local_profiles(id, name, avatar, role, pin_hash, created_at, updated_at)
             VALUES ('kept', 'Kept', '10000-00000', 'standard', 'pin', 1, 1);",
        )
        .await
        .expect("seed legacy profiles");

        normalize_profiles(&mut conn)
            .await
            .expect("normalize profiles");
        // Running the cleanup twice must be a safe no-op (idempotent startup).
        normalize_profiles(&mut conn)
            .await
            .expect("normalize profiles again");

        let mut rows = conn
            .query(
                "SELECT id, avatar, role, pin_hash FROM local_profiles
                 WHERE id IN ('owner', 'kid', 'kept') ORDER BY id",
                (),
            )
            .await
            .expect("query profiles");
        let mut observed = Vec::new();
        while let Some(row) = rows.next().await.expect("profile row") {
            observed.push((
                row.get::<String>(0).expect("id"),
                row.get::<String>(1).expect("avatar"),
                row.get::<String>(2).expect("role"),
                row.get::<Option<String>>(3).expect("pin"),
            ));
        }
        assert_eq!(observed.len(), 3, "normalization must not drop profiles");
        for (id, avatar, role, pin) in observed {
            assert!(pin.is_none(), "PIN hash must be cleared for {id}");
            assert_ne!(role, "kids", "Kids profiles must become standard");
            if id != "kept" {
                assert_eq!(avatar, "00016-00008");
            } else {
                assert_eq!(avatar, "10000-00000", "valid custom avatars must be kept");
            }
        }
    }

    #[tokio::test]
    async fn migration_three_creates_download_resume_metadata() {
        let mut conn = memory_connection().await;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS core_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .await
        .expect("create base tables");
        run_migrations(&mut conn).await.expect("run migrations");

        let mut rows = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'download_resume_metadata'",
                (),
            )
            .await
            .expect("query schema");
        assert!(
            rows.next().await.expect("schema row").is_some(),
            "v3 migration must create download_resume_metadata"
        );
        drop(rows);
        let mut rows = conn
            .query("SELECT MAX(version) FROM schema_migrations", ())
            .await
            .expect("query schema_migrations");
        let max_ver: i64 = rows
            .next()
            .await
            .expect("next row")
            .expect("row present")
            .get(0)
            .expect("version");
        assert_eq!(max_ver, 3);
    }

    #[tokio::test]
    async fn newer_additive_schema_version_preserves_tables_and_starts() {
        let mut conn = memory_connection().await;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS core_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .await
        .expect("create base tables");
        run_migrations(&mut conn)
            .await
            .expect("run base migrations");
        conn.execute_batch(
            "CREATE TABLE future_additive_metadata (
                id TEXT PRIMARY KEY,
                metadata TEXT NOT NULL
            );
            INSERT INTO schema_migrations(version, applied_at) VALUES (4, 1796710568);",
        )
        .await
        .expect("simulate additive v4 migration");

        run_migrations(&mut conn)
            .await
            .expect("additive v4 schema must remain runnable");

        let mut rows = conn
            .query("SELECT MAX(version) FROM schema_migrations", ())
            .await
            .expect("query schema_migrations");
        let max_ver: i64 = rows
            .next()
            .await
            .expect("next row")
            .expect("row present")
            .get(0)
            .expect("version");
        assert_eq!(max_ver, 4);
        drop(rows);
        let mut rows = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'future_additive_metadata'",
                (),
            )
            .await
            .expect("query schema");
        assert!(
            rows.next().await.expect("schema row").is_some(),
            "unknown additive tables must be preserved"
        );
    }

    #[tokio::test]
    async fn newer_schema_version_missing_required_table_is_rejected() {
        let mut conn = memory_connection().await;
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
             INSERT INTO schema_migrations(version, applied_at) VALUES (99, 1);",
        )
        .await
        .expect("seed incompatible schema");

        let err = run_migrations(&mut conn)
            .await
            .expect_err("missing core tables must fail");
        assert!(err.to_string().contains("missing required table"));
    }

    use credential_store::{CredentialError, CredentialStore, MemoryCredentialStore};

    fn temp_database_path(label: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("rustystremio-db-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp database directory");
        let path = dir.join("stremio.db");
        (dir, path)
    }

    async fn checkpoint_connection(conn: &Connection) {
        let mut rows = conn
            .query("PRAGMA wal_checkpoint(TRUNCATE);", ())
            .await
            .expect("checkpoint database");
        while rows.next().await.expect("read checkpoint row").is_some() {}
    }

    async fn enable_wal(conn: &Connection) {
        let mut rows = conn
            .query("PRAGMA journal_mode = WAL", ())
            .await
            .expect("enable WAL");
        while rows.next().await.expect("read journal_mode row").is_some() {}
    }

    fn assert_files_do_not_contain(database_path: &Path, needle: &[u8]) {
        let mut paths = vec![database_path.to_path_buf()];
        for suffix in ["-wal", "-shm"] {
            paths.push(database_sidecar_path(database_path, suffix));
        }
        for path in paths {
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path).expect("read database file");
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "plaintext canary leaked into {}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn new_database_is_encrypted_and_reopens_with_vault_key() {
        let (dir, path) = temp_database_path("encrypted-new");
        let store = MemoryCredentialStore::default();

        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("create encrypted database");
        let key = key.expect("a new database must be encrypted");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));

        let conn = db.connect().expect("connect encrypted database");
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings(key, value) VALUES ('canary', 'plaintext-canary-value');",
        )
        .await
        .expect("write canary row");
        checkpoint_connection(&conn).await;
        drop(conn);
        drop(db);

        assert_eq!(database_file_state(&path), DatabaseFileState::Encrypted);
        assert!(database_encryption_marker_path(&path).is_file());
        assert_files_do_not_contain(&path, b"plaintext-canary-value");

        let reference = CredentialRef::new(DATABASE_ENCRYPTION_KEY_REFERENCE)
            .expect("valid database key reference");
        let stored = store.get(&reference).await.expect("stored key");
        assert_eq!(stored.expose(), key.as_bytes());

        let (db, reopened_key) = open_or_migrate_database(&path, &store)
            .await
            .expect("reopen encrypted database");
        assert_eq!(
            reopened_key.as_deref().map(String::as_str),
            Some(key.as_str())
        );
        let conn = db.connect().expect("connect reopened database");
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'canary'", ())
            .await
            .expect("query canary");
        let row = rows
            .next()
            .await
            .expect("read canary row")
            .expect("canary row present");
        assert_eq!(
            row.get::<String>(0).expect("canary value"),
            "plaintext-canary-value"
        );
        drop(rows);
        drop(conn);
        drop(db);

        let mut wrong_key = key.as_str().to_owned();
        let replacement = if wrong_key.starts_with('0') { '1' } else { '0' };
        wrong_key.replace_range(0..1, &replacement.to_string());
        let wrong_result = database_builder(&path, Some(&wrong_key)).build().await;
        assert!(
            wrong_result.is_err(),
            "opening an encrypted database with the wrong key must fail"
        );
        drop(wrong_key);

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plaintext_database_migrates_once_preserving_rows_and_integrity() {
        let (dir, path) = temp_database_path("encrypted-migrate");
        let blob_bytes = b"blob-secret-canary".to_vec();
        {
            let db = database_builder(&path, None)
                .build()
                .await
                .expect("create plaintext database");
            let conn = db.connect().expect("connect plaintext database");
            enable_wal(&conn).await;
            conn.execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE core_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE local_profiles (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     avatar TEXT,
                     role TEXT NOT NULL CHECK(role IN ('owner', 'standard', 'kids')),
                     pin_hash TEXT,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE http_cache (
                     cache_key TEXT PRIMARY KEY,
                     resource_kind TEXT NOT NULL,
                     status INTEGER NOT NULL,
                     body BLOB NOT NULL,
                     etag TEXT,
                     last_modified TEXT,
                     stored_at INTEGER NOT NULL,
                     validated_at INTEGER NOT NULL,
                     accessed_at INTEGER NOT NULL,
                     size_bytes INTEGER NOT NULL
                 );
                 CREATE INDEX http_cache_accessed_idx ON http_cache(accessed_at);
                 INSERT INTO settings(key, value) VALUES ('canary', 'migration-secret-canary');
                 INSERT INTO core_storage(key, value) VALUES ('legacy', 'kept');
                 INSERT INTO local_profiles(id, name, avatar, role, pin_hash, created_at, updated_at)
                 VALUES ('owner', 'Owner', NULL, 'owner', NULL, 100, 100);",
            )
            .await
            .expect("seed plaintext schema");
            conn.execute(
                "INSERT INTO http_cache
                    (cache_key, resource_kind, status, body, etag, last_modified, stored_at, validated_at, accessed_at, size_bytes)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                vec![
                    turso::Value::Text("cache-key".to_owned()),
                    turso::Value::Text("meta".to_owned()),
                    turso::Value::Integer(200),
                    turso::Value::Blob(blob_bytes.clone()),
                    turso::Value::Null,
                    turso::Value::Null,
                    turso::Value::Integer(1),
                    turso::Value::Integer(1),
                    turso::Value::Integer(1),
                    turso::Value::Integer(blob_bytes.len() as i64),
                ],
            )
            .await
            .expect("insert blob row");
            checkpoint_connection(&conn).await;
            drop(conn);
            drop(db);
        }
        assert_eq!(database_file_state(&path), DatabaseFileState::Plaintext);

        let legacy_snapshot_dir = dir.join("database-backups").join("legacy-pre-migration");
        fs::create_dir_all(&legacy_snapshot_dir).expect("create legacy snapshot directory");
        let legacy_snapshot = legacy_snapshot_dir.join("stremio.db");
        fs::copy(&path, &legacy_snapshot).expect("create legacy plaintext snapshot");
        let user_backup_dir = dir.join("backups");
        fs::create_dir_all(&user_backup_dir).expect("create user backup directory");
        let user_backup = user_backup_dir.join("user-backup.zip");
        fs::write(&user_backup, b"user-backup-zip-canary").expect("create user backup ZIP");

        let store = MemoryCredentialStore::default();
        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("migrate plaintext database");
        let key = key.expect("migrated database must be encrypted");
        assert_eq!(database_file_state(&path), DatabaseFileState::Encrypted);
        assert!(database_encryption_marker_path(&path).is_file());

        let conn = db.connect().expect("connect migrated database");
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'canary'", ())
            .await
            .expect("query migrated settings");
        let row = rows.next().await.unwrap().expect("migrated setting row");
        assert_eq!(
            row.get::<String>(0).expect("migrated setting value"),
            "migration-secret-canary"
        );
        drop(rows);
        let mut rows = conn
            .query("SELECT value FROM core_storage WHERE key = 'legacy'", ())
            .await
            .expect("query migrated core_storage");
        let row = rows.next().await.unwrap().expect("migrated core row");
        assert_eq!(row.get::<String>(0).expect("core value"), "kept");
        drop(rows);
        let mut rows = conn
            .query(
                "SELECT body FROM http_cache WHERE cache_key = 'cache-key'",
                (),
            )
            .await
            .expect("query migrated blob");
        let row = rows.next().await.unwrap().expect("migrated blob row");
        assert_eq!(
            row.get_value(0).expect("blob value"),
            turso::Value::Blob(blob_bytes.clone())
        );
        drop(rows);
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'http_cache_accessed_idx'",
                (),
            )
            .await
            .expect("query migrated indexes");
        let row = rows.next().await.unwrap().expect("index count row");
        assert_eq!(row.get::<i64>(0).expect("index count"), 1);
        drop(rows);
        let mut integrity = conn
            .query("PRAGMA integrity_check", ())
            .await
            .expect("integrity check migrated database");
        let status = integrity
            .next()
            .await
            .unwrap()
            .expect("integrity status row")
            .get::<String>(0)
            .expect("integrity status");
        assert!(status.eq_ignore_ascii_case("ok"));
        drop(integrity);
        checkpoint_connection(&conn).await;
        drop(conn);
        drop(db);
        assert_files_do_not_contain(&path, b"migration-secret-canary");
        assert_files_do_not_contain(&path, &blob_bytes);

        let backups_root = dir.join("database-backups");
        let internal_backup_entries = || {
            fs::read_dir(&backups_root)
                .map(|entries| entries.flatten().count())
                .unwrap_or(0)
        };
        assert_eq!(
            internal_backup_entries(),
            0,
            "successful migration must remove the safety backup and legacy plaintext snapshots"
        );
        assert!(
            !legacy_snapshot.exists(),
            "legacy internal plaintext snapshot must be removed after migration"
        );
        assert_eq!(
            fs::read(&user_backup).expect("user backup ZIP must be preserved"),
            b"user-backup-zip-canary"
        );

        let (db, reopened_key) = open_or_migrate_database(&path, &store)
            .await
            .expect("reopen migrated database");
        assert_eq!(
            reopened_key.as_deref().map(String::as_str),
            Some(key.as_str())
        );
        assert_eq!(
            internal_backup_entries(),
            0,
            "reopen must not recreate plaintext backups"
        );
        assert!(
            user_backup.is_file(),
            "user backup ZIP must remain untouched"
        );
        let conn = db.connect().expect("connect reopened migrated database");
        conn.execute(
            "INSERT INTO settings(key, value) VALUES ('post', 'post-migration-secret')",
            (),
        )
        .await
        .expect("write post-migration row");
        checkpoint_connection(&conn).await;
        drop(conn);
        drop(db);
        assert_files_do_not_contain(&path, b"post-migration-secret");

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn vault_unavailable_falls_back_to_plaintext_and_migrates_later() {
        let (dir, path) = temp_database_path("encrypted-fallback");
        let store = MemoryCredentialStore::default();
        store.force_error(Some(CredentialError::Unavailable)).await;

        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("vault failure must not brick startup");
        assert!(key.is_none(), "fallback database must stay plaintext");
        let conn = db.connect().expect("connect fallback database");
        enable_wal(&conn).await;
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings(key, value) VALUES ('keep', 'me');",
        )
        .await
        .expect("write fallback row");
        checkpoint_connection(&conn).await;
        drop(conn);
        drop(db);
        assert_eq!(database_file_state(&path), DatabaseFileState::Plaintext);
        assert!(!database_encryption_marker_path(&path).exists());

        store.force_error(None).await;
        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("migrate after vault recovers");
        assert!(key.is_some());
        assert_eq!(database_file_state(&path), DatabaseFileState::Encrypted);
        assert!(database_encryption_marker_path(&path).is_file());
        let conn = db.connect().expect("connect recovered database");
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'keep'", ())
            .await
            .expect("query recovered row");
        let row = rows.next().await.unwrap().expect("recovered row present");
        assert_eq!(row.get::<String>(0).expect("recovered value"), "me");
        drop(rows);
        drop(conn);
        drop(db);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn encrypted_database_refuses_missing_vault_key() {
        let (dir, path) = temp_database_path("encrypted-missing-key");
        let store = MemoryCredentialStore::default();
        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("create encrypted database");
        assert!(key.is_some());
        {
            let conn = db.connect().expect("connect encrypted database");
            enable_wal(&conn).await;
            conn.execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO settings(key, value) VALUES ('keep', 'me');",
            )
            .await
            .expect("initialize encrypted database file");
            checkpoint_connection(&conn).await;
        }
        drop(db);

        let empty_store = MemoryCredentialStore::default();
        let error = open_or_migrate_database(&path, &empty_store)
            .await
            .expect_err("missing vault key must fail closed");
        assert!(error.to_string().contains("key is missing"));
        assert_eq!(database_file_state(&path), DatabaseFileState::Encrypted);
        assert!(database_encryption_marker_path(&path).is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reopen_pool_reads_existing_encrypted_database_and_rejects_missing_file() {
        let (dir, path) = temp_database_path("reopen-pool");
        let store = MemoryCredentialStore::default();
        {
            let (db, key) = open_or_migrate_database(&path, &store)
                .await
                .expect("create encrypted database");
            assert!(key.is_some());
            let conn = db.connect().expect("connect encrypted database");
            enable_wal(&conn).await;
            conn.execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO settings(key, value) VALUES ('reopen', 'preserved');",
            )
            .await
            .expect("seed encrypted database");
            checkpoint_connection(&conn).await;
            drop(conn);
            drop(db);
        }

        let (db, key, pool) = open_database_and_pool(&path, &store)
            .await
            .expect("reopen encrypted database and pool");
        assert!(key.is_some());
        let conn = pool.acquire().await.expect("acquire reopened connection");
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'reopen'", ())
            .await
            .expect("query reopened database");
        let row = rows.next().await.unwrap().expect("reopened row");
        assert_eq!(row.get::<String>(0).expect("row value"), "preserved");
        drop(rows);
        drop(conn);
        drop(pool);
        drop(db);

        let missing = dir.join("missing.db");
        let error = open_database_and_pool(&missing, &store)
            .await
            .err()
            .expect("missing database must not be synthesized");
        assert!(error.to_string().contains("cannot reopen missing"));
        assert!(!missing.exists());
        assert_eq!(database_file_state(&missing), DatabaseFileState::Missing);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_migration_keeps_plaintext_database_intact() {
        let (dir, path) = temp_database_path("encrypted-fail");
        {
            let db = database_builder(&path, None)
                .build()
                .await
                .expect("create plaintext database");
            let conn = db.connect().expect("connect plaintext database");
            enable_wal(&conn).await;
            conn.execute_batch(
                "CREATE TABLE parent (id TEXT PRIMARY KEY);
                 CREATE TABLE child (
                     id TEXT PRIMARY KEY,
                     parent_id TEXT NOT NULL REFERENCES parent(id)
                 );
                 INSERT INTO child(id, parent_id) VALUES ('orphan', 'missing-parent');",
            )
            .await
            .expect("seed invalid foreign key fixture");
            checkpoint_connection(&conn).await;
            drop(conn);
            drop(db);
        }

        let store = MemoryCredentialStore::default();
        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("failed migration must keep plaintext database usable");
        assert!(key.is_none());
        assert_eq!(database_file_state(&path), DatabaseFileState::Plaintext);
        assert!(!database_encryption_marker_path(&path).exists());
        let conn = db.connect().expect("connect intact plaintext database");
        let mut rows = conn
            .query("SELECT id FROM child", ())
            .await
            .expect("query plaintext rows");
        let row = rows.next().await.unwrap().expect("orphan row preserved");
        assert_eq!(row.get::<String>(0).expect("orphan id"), "orphan");
        drop(rows);
        drop(conn);
        drop(db);

        let leftover_temps = fs::read_dir(&dir)
            .expect("read temp dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".encrypt-"))
            .count();
        assert_eq!(
            leftover_temps, 0,
            "failed migration must clean temporary files"
        );
        let retained_backups = fs::read_dir(dir.join("database-backups"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            retained_backups, 0,
            "pre-swap failure must not leave backup copies"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cleanup_internal_plaintext_backups_removes_only_plaintext_snapshots() {
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-backup-cleanup-{}",
            uuid::Uuid::new_v4()
        ));
        let backups_root = dir.join("database-backups");
        let plain_dir = backups_root.join("plain-only");
        let mixed_dir = backups_root.join("mixed");
        fs::create_dir_all(&plain_dir).expect("create plain backup directory");
        fs::create_dir_all(&mixed_dir).expect("create mixed backup directory");
        let plain_snapshot = plain_dir.join("stremio.db");
        fs::write(
            &plain_snapshot,
            b"SQLite format 3\0plaintext-snapshot-canary",
        )
        .expect("write plaintext snapshot");
        let plain_wal = database_sidecar_path(&plain_snapshot, "-wal");
        fs::write(&plain_wal, b"wal-plaintext-canary").expect("write plaintext snapshot WAL");
        let encrypted_snapshot = mixed_dir.join("encrypted.db");
        fs::write(&encrypted_snapshot, b"Turso\0\x03encrypted-snapshot")
            .expect("write encrypted snapshot");
        let keep_file = mixed_dir.join("notes.txt");
        fs::write(&keep_file, b"keep").expect("write non-database file");

        let user_backups = dir.join("backups");
        fs::create_dir_all(&user_backups).expect("create user backups");
        let user_backup = user_backups.join("user-requested.db");
        fs::write(&user_backup, b"SQLite format 3\0user-backup-must-stay")
            .expect("write user backup fixture");

        let removed =
            cleanup_internal_plaintext_backups(&backups_root).expect("clean internal backups");
        assert_eq!(removed, 1);
        assert!(!plain_snapshot.exists());
        assert!(!plain_wal.exists());
        assert!(
            !plain_dir.exists(),
            "empty internal snapshot directory must be removed"
        );
        assert!(
            encrypted_snapshot.is_file(),
            "encrypted files must not be deleted"
        );
        assert!(
            keep_file.is_file(),
            "non-database files must not be deleted"
        );
        assert!(
            user_backup.is_file(),
            "user-requested backups must not be touched"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn encrypted_database_connections_work_through_pool() {
        let (dir, path) = temp_database_path("encrypted-pool");
        let store = MemoryCredentialStore::default();
        let (db, key) = open_or_migrate_database(&path, &store)
            .await
            .expect("create encrypted database");
        assert!(key.is_some());
        let pool = ConnectionPool::new(db.clone(), 2)
            .await
            .expect("build pool on encrypted database");
        let conn = pool.acquire().await.expect("lease connection");
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings(key, value) VALUES ('pool', 'pool-secret-canary');",
        )
        .await
        .expect("write through pooled connection");
        checkpoint_connection(&conn).await;
        drop(conn);
        let conn = pool.acquire().await.expect("lease second connection");
        let mut rows = conn
            .query("SELECT value FROM settings WHERE key = 'pool'", ())
            .await
            .expect("query through pooled connection");
        let row = rows.next().await.unwrap().expect("pool row");
        assert_eq!(
            row.get::<String>(0).expect("pool value"),
            "pool-secret-canary"
        );
        drop(rows);
        drop(conn);
        drop(pool);
        drop(db);

        assert_eq!(database_file_state(&path), DatabaseFileState::Encrypted);
        assert_files_do_not_contain(&path, b"pool-secret-canary");
        let _ = fs::remove_dir_all(dir);
    }
}
