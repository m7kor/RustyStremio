use crate::db_pool::{ConnectionPool, PooledConnection, configured_pool_size};
use std::sync::{
    Mutex, MutexGuard, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
use turso::{Builder, Connection, Database};

static DB: OnceLock<Mutex<Option<Database>>> = OnceLock::new();
static DB_POOL: OnceLock<std::sync::Arc<ConnectionPool>> = OnceLock::new();
static LOG_INSERTS_SINCE_CLEANUP: AtomicUsize = AtomicUsize::new(0);

const DB_BUSY_TIMEOUT_MS: u64 = crate::db_pool::DB_BUSY_TIMEOUT_MS;
const SHUTDOWN_CHECKPOINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_LOG_ROWS: i64 = 10_000;
const LOG_CLEANUP_INTERVAL: usize = 64;
const LATEST_SCHEMA_VERSION: i64 = 3;

#[tracing::instrument(skip(database_path))]
#[cfg_attr(feature = "profiling", hotpath::measure)]
pub async fn init_db(database_path: &Path) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    create_pre_migration_backup(database_path)?;
    let db_path = database_path.to_string_lossy().into_owned();
    tracing::info!(path = %db_path, "Initializing Turso local database...");
    let db = Builder::new_local(&db_path).build().await?;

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
    DB_POOL
        .set(pool)
        .map_err(|_| anyhow::anyhow!("DB connection pool already initialized"))?;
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

/// Pre-migration snapshots are raw SQLite copies, so legacy plaintext Stremio
/// tokens could otherwise survive on disk after the live database has been
/// migrated to the OS vault. Rewrite every known snapshot in place to hold
/// only the vault sentinel and clear legacy PIN hashes. Safe to run repeatedly.
pub async fn sanitize_pre_migration_backups() -> anyhow::Result<usize> {
    let root = crate::paths::get().root().join("database-backups");
    if !root.is_dir() {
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
    let pool = DB_POOL
        .get()
        .ok_or_else(|| anyhow::anyhow!("DB not initialized"))?;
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
    let connection = if let Some(pool) = DB_POOL.get() {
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
}
