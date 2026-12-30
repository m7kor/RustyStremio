use std::{
    ops::{Deref, DerefMut},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::anyhow;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use turso::{Connection, Database};

pub(crate) const DB_BUSY_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_POOL_SIZE: usize = 4;
const MAX_POOL_SIZE: usize = 8;

/// Bounded pool of Turso connections. Read-only and independent writes can
/// proceed concurrently up to `size`, while SQLite/Turso still serializes
/// conflicting writes through WAL + `busy_timeout`, instead of every UI query
/// queueing behind one global mutex.
pub struct ConnectionPool {
    database: StdMutex<Option<Database>>,
    size: usize,
    idle: Arc<Mutex<Vec<Arc<Mutex<Connection>>>>>,
    permits: Arc<Semaphore>,
    closed: Arc<AtomicBool>,
}

/// A leased pooled connection that returns itself to the pool when dropped.
pub struct PooledConnection {
    connection: Option<Arc<Mutex<Connection>>>,
    guard: Option<OwnedMutexGuard<Connection>>,
    permit: Option<OwnedSemaphorePermit>,
    idle: Arc<Mutex<Vec<Arc<Mutex<Connection>>>>>,
}

impl Deref for PooledConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("pooled connection guard exists until drop")
    }
}

impl DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_deref_mut()
            .expect("pooled connection guard exists until drop")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        let (Some(connection), Some(permit)) = (self.connection.take(), self.permit.take()) else {
            return;
        };
        // Release the connection mutex before publishing the handle back to
        // the idle list so the next lease can lock it immediately.
        self.guard.take();

        if let Ok(mut idle) = self.idle.try_lock() {
            idle.push(connection);
            drop(permit);
            return;
        }

        let idle = self.idle.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    idle.lock().await.push(connection);
                    drop(permit);
                });
            }
            Err(_) => {
                // Runtime is gone; dropping both closes the connection and
                // releases the permit slot.
                drop(connection);
                drop(permit);
            }
        }
    }
}

impl ConnectionPool {
    pub async fn new(database: Database, requested_size: usize) -> anyhow::Result<Arc<Self>> {
        let size = requested_size.clamp(1, MAX_POOL_SIZE);
        let mut idle = Vec::with_capacity(size);
        for _ in 0..size {
            let connection = database.connect()?;
            configure_connection(&connection).await?;
            idle.push(Arc::new(Mutex::new(connection)));
        }
        Ok(Arc::new(Self {
            database: StdMutex::new(Some(database)),
            size,
            idle: Arc::new(Mutex::new(idle)),
            permits: Arc::new(Semaphore::new(size)),
            closed: Arc::new(AtomicBool::new(false)),
        }))
    }

    pub async fn acquire(self: &Arc<Self>) -> anyhow::Result<PooledConnection> {
        if self.closed.load(Ordering::Acquire) {
            return Err(anyhow!("DB is shutting down"));
        }
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("DB connection pool is closed"))?;
        if self.closed.load(Ordering::Acquire) {
            return Err(anyhow!("DB is shutting down"));
        }

        let connection = {
            let mut idle = self.idle.lock().await;
            match idle.pop() {
                Some(connection) => connection,
                None => {
                    // Recover from a connection lost during runtime teardown.
                    drop(idle);
                    let database = self
                        .database
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                        .ok_or_else(|| anyhow!("DB is shutting down"))?;
                    let connection = database.connect()?;
                    configure_connection(&connection).await?;
                    Arc::new(Mutex::new(connection))
                }
            }
        };
        let guard = connection.clone().lock_owned().await;
        Ok(PooledConnection {
            connection: Some(connection),
            guard: Some(guard),
            permit: Some(permit),
            idle: self.idle.clone(),
        })
    }

    /// Stops new leases, waits for all active leases to return, and returns one
    /// locked connection suitable for a final WAL checkpoint. Other connections
    /// and the database handle are released.
    pub async fn close(&self) -> Option<OwnedMutexGuard<Connection>> {
        self.closed.store(true, Ordering::Release);
        let permits = self
            .permits
            .clone()
            .acquire_many_owned(self.size as u32)
            .await
            .ok()?;
        let mut connections = {
            let mut idle = self.idle.lock().await;
            std::mem::take(&mut *idle)
        };
        // Every permit is now held, so no PooledConnection remains alive and
        // no Drop task is still holding a permit or a connection.
        drop(permits);
        let connection = connections.pop()?;
        drop(connections);
        let _ = self
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Some(connection.lock_owned().await)
    }
}

pub fn configured_pool_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("STREMIO_DB_POOL_SIZE")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map(|value| value.clamp(1, MAX_POOL_SIZE))
            .unwrap_or(DEFAULT_POOL_SIZE)
    })
}

async fn configure_connection(connection: &Connection) -> anyhow::Result<()> {
    connection
        .execute_batch(&format!(
            "PRAGMA busy_timeout = {DB_BUSY_TIMEOUT_MS};
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8000;"
        ))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn memory_database() -> Database {
        turso::Builder::new_local(":memory:")
            .build()
            .await
            .expect("build in-memory database")
    }

    #[tokio::test]
    async fn pool_leases_multiple_connections_and_blocks_beyond_capacity() {
        let pool = ConnectionPool::new(memory_database().await, 2)
            .await
            .expect("pool");
        let first = pool.acquire().await.expect("first lease");
        let second = pool.acquire().await.expect("second lease");

        let mut third = tokio::spawn({
            let pool = pool.clone();
            async move { pool.acquire().await.map(|_| ()) }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut third)
                .await
                .is_err(),
            "third lease must wait for a free pool slot"
        );

        drop(first);
        tokio::time::timeout(Duration::from_secs(1), third)
            .await
            .expect("third lease resumes after release")
            .expect("task")
            .expect("third lease acquired");
        drop(second);
    }

    #[tokio::test]
    async fn close_waits_for_active_leases_and_rejects_new_ones() {
        let pool = ConnectionPool::new(memory_database().await, 1)
            .await
            .expect("pool");
        let lease = pool.acquire().await.expect("lease");
        let close_task = tokio::spawn({
            let pool = pool.clone();
            async move { pool.close().await.is_some() }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !close_task.is_finished(),
            "close must wait for active lease"
        );
        assert!(
            pool.acquire().await.is_err(),
            "closed pool must reject new leases"
        );
        drop(lease);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), close_task)
                .await
                .expect("close finishes")
                .expect("task")
        );
    }
}
