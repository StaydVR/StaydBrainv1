use crate::{Result, fs};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, limits::Limit};
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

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
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        fs::reject_symlink_chain(Path::new(&name), dir)?;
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
