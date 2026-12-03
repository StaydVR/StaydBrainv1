use crate::{Error, Result, fs};
use rusqlite::{
    Connection, DropBehavior, OpenFlags, Transaction, TransactionBehavior, limits::Limit,
};
use std::{
    fs::File,
    ops::{Deref, DerefMut},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, Instant},
};

const SCHEMA: &str = include_str!("schema.sql");
const CHUNK_COLUMNS: [&str; 7] = [
    "id",
    "page_id",
    "heading",
    "heading_line",
    "start_line",
    "end_line",
    "body",
];

pub fn connect(path: &Path, initialize: bool) -> Result<Connection> {
    let mut conn = open(path, false)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    if initialize {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        let mut statement = tx.prepare("PRAGMA table_info(chunks)")?;
        let columns: Vec<String> = statement
            .query_map([], |row| row.get(1))?
            .collect::<rusqlite::Result<_>>()?;
        let fts: String = tx.query_row(
            "SELECT sql FROM sqlite_master WHERE name='chunks_fts'",
            [],
            |row| row.get(0),
        )?;
        drop(statement);
        if columns.len() != CHUNK_COLUMNS.len()
            || columns
                .iter()
                .any(|name| !CHUNK_COLUMNS.contains(&name.as_str()))
            || !fts.to_ascii_lowercase().contains("porter unicode61")
        {
            tx.execute_batch("DROP TABLE chunks_fts; DROP TABLE chunks; DROP TABLE vocabulary;")?;
            tx.execute_batch(SCHEMA)?;
        }
        tx.execute_batch("CREATE INDEX IF NOT EXISTS chunks_page ON chunks(page_id,start_line); PRAGMA user_version=2;")?;
        tx.commit()?;
    }
    conn.execute_batch("PRAGMA trusted_schema=OFF;")?;
    Ok(conn)
}

pub(crate) fn open(path: &Path, read_only: bool) -> Result<Connection> {
    let dir = fs::parent(path)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        fs::reject_symlink_chain(&fs::suffixed(path, suffix), dir)?;
    }
    if !read_only
        && !path.exists()
        && SIDECARS
            .iter()
            .any(|suffix| fs::suffixed(path, suffix).exists())
    {
        return Err(Error::new(
            "DatabaseError",
            "index sidecars exist without their database",
        ));
    }
    let flags = OpenFlags::SQLITE_OPEN_NOFOLLOW
        | if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
    let conn = Connection::open_with_flags(path, flags)?;
    if !read_only {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    conn.busy_timeout(Duration::from_secs(5))?;
    for (kind, value) in [
        (Limit::SQLITE_LIMIT_LENGTH, 16 * 1024 * 1024),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 1024 * 1024),
        (Limit::SQLITE_LIMIT_COLUMN, 256),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 32),
        (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 512),
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 4096),
    ] {
        conn.set_limit(kind, value)?;
    }
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(conn)
}

const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Keep the shared generation guard until SQLite has closed the connection.
pub(crate) struct IndexConnection {
    conn: Connection,
    _generation: File,
}

impl Deref for IndexConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl DerefMut for IndexConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

pub(crate) fn open_index(
    path: &Path,
    initialize: bool,
    read_only: bool,
) -> Result<IndexConnection> {
    let guard = fs::lock_directory_shared(&fs::parent(path)?.join("state"))?;
    let conn = if read_only {
        let conn = open(path, true)?;
        conn.execute_batch("PRAGMA query_only=ON;")?;
        conn
    } else {
        connect(path, initialize)?
    };
    Ok(IndexConnection {
        conn,
        _generation: guard,
    })
}

fn clean(path: &Path, include_db: bool) -> Result<()> {
    let mut result = Ok(());
    for suffix in SIDECARS {
        result = result.and(fs::unlink(&fs::suffixed(path, suffix)));
    }
    if include_db {
        result = result.and(fs::unlink(path));
    }
    result.and(fs::sync_dir(fs::parent(path)?))
}

pub(crate) fn rebuild<T>(
    path: &Path,
    populate: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let replacement = fs::suffixed(path, ".new");
    clean(&replacement, true)?;
    let result = (|| {
        let mut conn = connect(&replacement, true)?;
        let result = populate(&mut conn)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
        drop(conn);
        fs::open_read(&replacement)?.sync_all()?;
        clean(&replacement, false)?;
        replace(path, &replacement, |from, to| {
            Ok(std::fs::rename(from, to)?)
        })?;
        Ok(result)
    })();
    let cleanup = clean(&replacement, true);
    result.and_then(|value| cleanup.map(|()| value))
}

fn quiesce(conn: &Connection) -> rusqlite::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result: rusqlite::Result<bool> = (|| {
            let mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
            if mode != "delete" {
                return Ok(false);
            }
            lock_rollback_generation(conn, |transaction| {
                transaction.query_row("PRAGMA journal_mode", [], |r| r.get(0))
            })
        })();
        match result {
            Ok(true) => return Ok(()),
            Err(ref error)
                if !matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                return result.map(|_| ());
            }
            _ if Instant::now() >= deadline => {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("index is busy during rebuild".into()),
                ));
            }
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn lock_rollback_generation(
    conn: &Connection,
    journal_mode: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<String>,
) -> rusqlite::Result<bool> {
    let mut transaction = Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    if journal_mode(&transaction)? == "delete" {
        // Keep SQLite's exclusive rollback-journal lock until publication ends.
        transaction.set_drop_behavior(DropBehavior::Ignore);
        return Ok(true);
    }
    transaction.rollback()?;
    Ok(false)
}

fn replace(
    path: &Path,
    replacement: &Path,
    publish: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let dir = fs::parent(path)?;
    let _exclusive = fs::lock_directory(&dir.join("state"))?;
    let result = (|| {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            fs::reject_symlink_chain(&fs::suffixed(path, suffix), dir)?;
        }
        // The native guard blocks new native opens. SQLite's rollback-journal
        // exclusive lock also drains readers using the Python connection API.
        let _old = if path.exists() {
            let conn = open(path, false)?;
            match quiesce(&conn) {
                Ok(()) => Some(conn),
                Err(error)
                    if matches!(
                        error.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::NotADatabase
                                | rusqlite::ErrorCode::DatabaseCorrupt
                        )
                    ) =>
                {
                    // Close any SQLite handles before retiring a corrupt generation.
                    drop(conn);
                    None
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        clean(path, false)?;
        // The old database is recoverable until this single atomic rename.
        let installed = publish(replacement, path);
        installed.and(fs::sync_dir(dir))
    })();
    result.and(fs::sync_dir(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_index(path: &Path, generation: i64) {
        let conn = connect(path, true).unwrap();
        conn.execute_batch("CREATE TABLE generation(id INTEGER);")
            .unwrap();
        conn.execute("INSERT INTO generation VALUES (?)", [generation])
            .unwrap();
    }

    fn generation(path: &Path) -> i64 {
        let conn = open(path, true).unwrap();
        conn.query_row("SELECT id FROM generation", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn rolls_back_exclusive_transaction_before_retry() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(!lock_rollback_generation(&conn, |_| Ok("wal".into())).unwrap());
        assert!(conn.is_autocommit());
        let retry = lock_rollback_generation(&conn, |_| {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        });
        assert_eq!(
            retry.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!(conn.is_autocommit());
        assert!(lock_rollback_generation(&conn, |_| Ok("delete".into())).unwrap());
        assert!(!conn.is_autocommit());
    }

    #[test]
    fn replacement_recovers_before_and_after_atomic_rename() {
        use std::process::{Command, exit};
        if let Some(dir) = std::env::var_os("STAYDBRAIN_SWAP_TEST_DIR") {
            let path = Path::new(&dir).join("index.sqlite3");
            let replacement = fs::suffixed(&path, ".new");
            replace(&path, &replacement, |from, to| {
                if std::env::var_os("STAYDBRAIN_SWAP_TEST_AFTER").is_some() {
                    std::fs::rename(from, to)?;
                }
                // Terminate without unwinding or running any cleanup.
                exit(79);
            })
            .unwrap();
            unreachable!();
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("state")).unwrap();
        let path = root.join("index.sqlite3");
        let next = fs::suffixed(&path, ".new");
        write_index(&path, 1);
        write_index(&next, 2);
        open(&next, false)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=DELETE;")
            .unwrap();
        for update in [false, true] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "db::tests::replacement_recovers_before_and_after_atomic_rename",
                ])
                .env("STAYDBRAIN_SWAP_TEST_DIR", &root)
                .env_remove("STAYDBRAIN_SWAP_TEST_AFTER");
            if update {
                child.env("STAYDBRAIN_SWAP_TEST_AFTER", "1");
            }
            let interrupted = child.output().unwrap();
            assert_eq!(
                interrupted.status.code(),
                Some(79),
                "swap child did not reach boundary"
            );
            assert_eq!(generation(&path), if update { 2 } else { 1 });
            assert!(
                SIDECARS
                    .iter()
                    .all(|suffix| !fs::suffixed(&path, suffix).exists())
            );
        }
        for suffix in SIDECARS {
            std::fs::write(fs::suffixed(&next, suffix), b"interrupted staging").unwrap();
        }
        let failed: Result<()> = rebuild(&path, |_| Err(Error::validation("staging failed")));
        assert!(failed.is_err());
        assert!(!next.exists());
        assert!(
            SIDECARS
                .iter()
                .all(|suffix| !fs::suffixed(&next, suffix).exists())
        );
        assert_eq!(generation(&path), 2);
        rebuild(&path, |conn| {
            conn.execute_batch(
                "CREATE TABLE generation(id INTEGER); INSERT INTO generation VALUES(3);",
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(generation(&path), 3);
    }
}
