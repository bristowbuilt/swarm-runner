//! Single-writer thread plus a read-only WAL connection pool.
//!
//! All writes are serialized through one dedicated `std::thread` that owns the
//! only read-write connection, so writers never contend for the SQLite lock.
//! Reads run on `spawn_blocking` against read-only WAL connections, gated by a
//! semaphore, so UI/MCP snapshot reads never block (or are blocked by) writes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::error::StoreError;
use crate::migrations;

/// Default number of read-only connections in the WAL read pool.
pub const DEFAULT_READ_POOL_SIZE: usize = 4;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

type WriteJob = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Debug)]
struct ReadPool {
    conns: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl ReadPool {
    fn take(&self) -> Result<Connection, StoreError> {
        let mut conns = self
            .conns
            .lock()
            .map_err(|_poisoned| StoreError::ChannelClosed)?;
        conns.pop().ok_or(StoreError::ChannelClosed)
    }

    fn give_back(&self, conn: Connection) {
        if let Ok(mut conns) = self.conns.lock() {
            conns.push(conn);
        }
    }
}

/// Handle to one SQLite database file; cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct Db {
    writer: mpsc::UnboundedSender<WriteJob>,
    readers: Arc<ReadPool>,
}

impl Db {
    /// Opens (creating if needed) the database, applies `schema` migrations on the
    /// writer thread, then opens `read_pool_size` read-only connections.
    pub(crate) async fn open(
        path: &Path,
        schema: &'static [&'static str],
        read_pool_size: usize,
    ) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::task::spawn_blocking({
                let parent = parent.to_path_buf();
                move || std::fs::create_dir_all(parent)
            })
            .await
            .map_err(|_join| StoreError::ChannelClosed)??;
        }
        let writer = spawn_writer(path.to_path_buf(), schema).await?;
        let size = read_pool_size.max(1);
        let path = path.to_path_buf();
        let conns = tokio::task::spawn_blocking(move || {
            (0..size)
                .map(|_| open_reader(&path))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(|_join| StoreError::ChannelClosed)??;
        Ok(Self {
            writer,
            readers: Arc::new(ReadPool {
                conns: Mutex::new(conns),
                permits: Arc::new(Semaphore::new(size)),
            }),
        })
    }

    /// Runs `job` on the single writer thread. SQLite constraint failures are
    /// reported as `StoreError::ConstraintViolation`.
    pub(crate) async fn write<T, F>(&self, job: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.writer
            .send(Box::new(move |conn| {
                // The caller may have been cancelled; nothing to report then.
                let _ignored = tx.send(job(conn).map_err(StoreError::classify));
            }))
            .map_err(|_closed| StoreError::ChannelClosed)?;
        rx.await.map_err(|_closed| StoreError::ChannelClosed)?
    }

    /// Runs `job` on a pooled read-only connection inside `spawn_blocking`.
    pub(crate) async fn read<T, F>(&self, job: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let permit = Arc::clone(&self.readers.permits)
            .acquire_owned()
            .await
            .map_err(|_closed| StoreError::ChannelClosed)?;
        let pool = Arc::clone(&self.readers);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut conn = pool.take()?;
            let out = job(&mut conn);
            pool.give_back(conn);
            out
        })
        .await
        .map_err(|_join| StoreError::ChannelClosed)?
    }
}

async fn spawn_writer(
    path: PathBuf,
    schema: &'static [&'static str],
) -> Result<mpsc::UnboundedSender<WriteJob>, StoreError> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<WriteJob>();
    std::thread::Builder::new()
        .name("swarm-store-writer".to_owned())
        .spawn(move || {
            let mut conn = match open_writer(&path, schema) {
                Ok(conn) => conn,
                Err(err) => {
                    let _ignored = ready_tx.send(Err(err));
                    return;
                }
            };
            if ready_tx.send(Ok(())).is_err() {
                return;
            }
            // Exits once every `Db` clone (and thus every sender) is dropped.
            while let Some(job) = job_rx.blocking_recv() {
                job(&mut conn);
            }
        })?;
    ready_rx
        .await
        .map_err(|_closed| StoreError::ChannelClosed)??;
    Ok(job_tx)
}

fn open_writer(path: &Path, schema: &[&str]) -> Result<Connection, StoreError> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::MigrationFailed(format!(
            "journal_mode=WAL not applied (got '{mode}')"
        )));
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    migrations::migrate(&mut conn, schema)?;
    Ok(conn)
}

fn open_reader(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}
