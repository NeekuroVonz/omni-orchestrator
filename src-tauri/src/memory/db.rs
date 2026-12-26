use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use rusqlite::auto_extension::RawAutoExtension;

/// Ordered and append-only: never edit an entry that has shipped.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_security.sql"),
    include_str!("migrations/002_memory.sql"),
    include_str!("migrations/003_memory_agent.sql"),
    include_str!("migrations/004_tools_and_skills.sql"),
];

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("could not open the data folder: {0}")]
    Io(#[from] std::io::Error),
    #[error("this data was written by a newer version of the app")]
    TooNew,
    #[error("the database task stopped unexpectedly")]
    TaskFailed,
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        load_vector_search()?;
        Self::init(Connection::open(path)?)
    }

    /// For tests.
    pub fn in_memory() -> Result<Self, DbError> {
        load_vector_search()?;
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self, DbError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;

        let applied: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if applied > latest_version() {
            return Err(DbError::TooNew);
        }
        for (version, sql) in (1u32..).zip(MIGRATIONS) {
            if version > applied {
                let tx = conn.transaction()?;
                tx.execute_batch(sql)?;
                tx.pragma_update(None, "user_version", version)?;
                tx.commit()?;
            }
        }
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    /// Runs `f` on a blocking thread, so SQLite never stalls the async runtime.
    pub async fn call<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock().unwrap_or_else(PoisonError::into_inner);
            f(&mut conn)
        })
        .await
        .map_err(|_| DbError::TaskFailed)?
        .map_err(DbError::from)
    }
}

/// Adds `sqlite-vec` to every connection opened after this. Repeating it does nothing.
#[allow(unsafe_code)]
fn load_vector_search() -> Result<(), DbError> {
    // SAFETY: `sqlite3_vec_init` is a SQLite extension entry point. The crate declares it
    // without its arguments, but the C function has exactly this signature. It neither
    // opens nor closes a connection, nor touches the list of extensions.
    unsafe {
        let init = std::mem::transmute::<unsafe extern "C" fn(), RawAutoExtension>(
            sqlite_vec::sqlite3_vec_init,
        );
        rusqlite::auto_extension::register_auto_extension(init)?;
    }
    Ok(())
}

const fn latest_version() -> u32 {
    MIGRATIONS.len() as u32
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_run_once_and_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omni.db");
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let version: u32 = db
                .call(|c| c.pragma_query_value(None, "user_version", |r| r.get(0)))
                .await
                .unwrap();
            assert_eq!(version, latest_version());
        }
    }

    #[tokio::test]
    async fn refuses_a_database_from_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omni.db");
        let db = Db::open(&path).unwrap();
        db.call(|c| c.pragma_update(None, "user_version", 999))
            .await
            .unwrap();
        drop(db);
        assert!(matches!(Db::open(&path), Err(DbError::TooNew)));
    }

    #[tokio::test]
    async fn audit_log_rejects_changes() {
        let db = Db::in_memory().unwrap();
        db.call(|c| {
            c.execute(
                "INSERT INTO audit_log (request_id, at, actor, action, tier, decision)
                 VALUES ('r', 0, 'user', 'x', 2, 'pending')",
                [],
            )
        })
        .await
        .unwrap();
        for sql in [
            "UPDATE audit_log SET decision = 'approved'",
            "DELETE FROM audit_log",
        ] {
            assert!(db.call(move |c| c.execute(sql, [])).await.is_err());
        }
    }
}
