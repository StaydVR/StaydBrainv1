from __future__ import annotations

import sqlite3
import time
from contextlib import closing, contextmanager
from pathlib import Path
from typing import Iterator


SCHEMA = """
CREATE TABLE IF NOT EXISTS pages (
  id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE, path TEXT NOT NULL UNIQUE,
  title TEXT NOT NULL, type TEXT NOT NULL, created TEXT NOT NULL, updated TEXT NOT NULL,
  body TEXT NOT NULL, content_hash TEXT NOT NULL, storage_tier TEXT NOT NULL,
  deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1)), indexed_at TEXT NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS pages_fts USING fts5(
  page_id UNINDEXED, slug, title, body, tokenize='unicode61'
);
CREATE TABLE IF NOT EXISTS chunks (
  id TEXT PRIMARY KEY, page_id TEXT NOT NULL, heading TEXT NOT NULL,
  heading_line INTEGER NOT NULL CHECK(heading_line >= 0),
  start_line INTEGER NOT NULL CHECK(start_line >= 1),
  end_line INTEGER NOT NULL CHECK(end_line >= start_line), body TEXT NOT NULL,
  FOREIGN KEY(page_id) REFERENCES pages(id) ON DELETE CASCADE
);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
  chunk_id UNINDEXED, page_id UNINDEXED, slug, title, heading, body,
  tokenize='porter unicode61 remove_diacritics 2'
);
CREATE TABLE IF NOT EXISTS vocabulary (
  term TEXT PRIMARY KEY, document_frequency INTEGER NOT NULL CHECK(document_frequency >= 1)
);
CREATE TABLE IF NOT EXISTS links (
  source_id TEXT NOT NULL, target_ref TEXT NOT NULL, target_id TEXT, link_type TEXT NOT NULL, line INTEGER NOT NULL,
  PRIMARY KEY(source_id,target_ref,link_type,line),
  FOREIGN KEY(source_id) REFERENCES pages(id) ON DELETE CASCADE,
  FOREIGN KEY(target_id) REFERENCES pages(id) ON DELETE SET NULL
);
CREATE TABLE IF NOT EXISTS facts (
  page_id TEXT NOT NULL, subject TEXT NOT NULL, predicate TEXT NOT NULL, object TEXT NOT NULL, line INTEGER NOT NULL,
  PRIMARY KEY(page_id,subject,predicate,object,line), FOREIGN KEY(page_id) REFERENCES pages(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, started TEXT NOT NULL,
  finished TEXT, status TEXT NOT NULL, dry_run INTEGER NOT NULL CHECK(dry_run IN (0,1)), summary TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS audit (
  seq INTEGER PRIMARY KEY, at TEXT NOT NULL, action TEXT NOT NULL, object_hash TEXT NOT NULL,
  detail TEXT NOT NULL, prev_hash TEXT NOT NULL, event_hash TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS source_checkpoints (
  source_id TEXT NOT NULL, source_path TEXT NOT NULL, content_hash TEXT NOT NULL,
  checked_at TEXT NOT NULL, PRIMARY KEY(source_id,source_path)
);
CREATE INDEX IF NOT EXISTS pages_updated ON pages(updated);
CREATE INDEX IF NOT EXISTS facts_key ON facts(subject,predicate);
CREATE INDEX IF NOT EXISTS links_target ON links(target_id);
"""

CHUNK_COLUMNS = {"id", "page_id", "heading", "heading_line", "start_line", "end_line", "body"}


def _migrate(conn: sqlite3.Connection) -> None:
    chunk_row = conn.execute("SELECT sql FROM sqlite_master WHERE name=?", ("chunks",)).fetchone()
    fts_row = conn.execute("SELECT sql FROM sqlite_master WHERE name=?", ("chunks_fts",)).fetchone()
    vocabulary_row = conn.execute("SELECT sql FROM sqlite_master WHERE name=?", ("vocabulary",)).fetchone()
    columns = {row[1] for row in conn.execute("PRAGMA table_info(chunks)")} if chunk_row else set()
    fts_sql = str(fts_row[0]).casefold() if fts_row else ""
    if columns == CHUNK_COLUMNS and "porter unicode61" in fts_sql and vocabulary_row:
        conn.execute("CREATE INDEX IF NOT EXISTS chunks_page ON chunks(page_id,start_line)")
        conn.execute("PRAGMA user_version=2")
        return
    conn.execute("DROP TABLE IF EXISTS chunks_fts")
    conn.execute("DROP TABLE IF EXISTS chunks")
    conn.execute("DROP TABLE IF EXISTS vocabulary")
    conn.executescript("""
    CREATE TABLE chunks (
      id TEXT PRIMARY KEY, page_id TEXT NOT NULL, heading TEXT NOT NULL,
      heading_line INTEGER NOT NULL CHECK(heading_line >= 0),
      start_line INTEGER NOT NULL CHECK(start_line >= 1),
      end_line INTEGER NOT NULL CHECK(end_line >= start_line), body TEXT NOT NULL,
      FOREIGN KEY(page_id) REFERENCES pages(id) ON DELETE CASCADE
    );
    CREATE VIRTUAL TABLE chunks_fts USING fts5(
      chunk_id UNINDEXED, page_id UNINDEXED, slug, title, heading, body,
      tokenize='porter unicode61 remove_diacritics 2'
    );
    CREATE TABLE vocabulary (
      term TEXT PRIMARY KEY, document_frequency INTEGER NOT NULL CHECK(document_frequency >= 1)
    );
    CREATE INDEX chunks_page ON chunks(page_id,start_line);
    PRAGMA user_version=2;
    """)


def _limits(conn: sqlite3.Connection) -> None:
    if not hasattr(conn, "setlimit"):
        return
    for category, value in (
        (sqlite3.SQLITE_LIMIT_LENGTH, 16 * 1024 * 1024),
        (sqlite3.SQLITE_LIMIT_SQL_LENGTH, 1 * 1024 * 1024),
        (sqlite3.SQLITE_LIMIT_COLUMN, 256),
        (sqlite3.SQLITE_LIMIT_COMPOUND_SELECT, 32),
        (sqlite3.SQLITE_LIMIT_VARIABLE_NUMBER, 512),
        (sqlite3.SQLITE_LIMIT_ATTACHED, 0),
        (sqlite3.SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 4096),
    ):
        conn.setlimit(category, value)


def connect(path: Path, *, initialize: bool = True, read_only: bool = False) -> sqlite3.Connection:
    target = path.absolute().as_uri() + "?mode=ro" if read_only else path
    conn = sqlite3.connect(target, uri=read_only, timeout=5.0)
    try:
        if not read_only:
            path.chmod(0o600)
        conn.row_factory = sqlite3.Row
        _limits(conn)
        conn.execute("PRAGMA foreign_keys=ON")
        conn.execute("PRAGMA busy_timeout=5000")
        if not read_only:
            conn.execute("PRAGMA journal_mode=WAL")
            conn.execute("PRAGMA synchronous=FULL")
        if initialize and not read_only:
            conn.executescript(SCHEMA)
            _migrate(conn)
        try:
            conn.execute("PRAGMA trusted_schema=OFF")
        except sqlite3.DatabaseError:
            # Older SQLite versions do not expose this hardening pragma.
            pass
        return conn
    except BaseException:
        conn.close()
        raise


@contextmanager
def connection(path: Path, *, initialize: bool = True, read_only: bool = False) -> Iterator[sqlite3.Connection]:
    """Finish the transaction and release SQLite's file locks at scope exit."""
    with closing(connect(path, initialize=initialize, read_only=read_only)) as conn, conn:
        yield conn


@contextmanager
def transaction(conn: sqlite3.Connection) -> Iterator[sqlite3.Connection]:
    conn.execute("BEGIN IMMEDIATE")
    try:
        yield conn
    except BaseException:
        conn.rollback()
        raise
    else:
        conn.commit()

@contextmanager
def retire_index(path: Path) -> Iterator[None]:
    """Drain SQLite readers and hold the old generation until publication."""
    if not path.exists():
        yield
        return

    conn = sqlite3.connect(path.as_uri() + "?mode=rw", uri=True, timeout=0.1, isolation_level=None)
    try:
        deadline = time.monotonic() + 5
        while True:
            try:
                conn.execute("PRAGMA synchronous=FULL")
                mode, = conn.execute("PRAGMA journal_mode=DELETE").fetchone()
                if mode == "delete":
                    conn.execute("BEGIN EXCLUSIVE")
                    mode, = conn.execute("PRAGMA journal_mode").fetchone()
                    if mode == "delete":
                        break
            except sqlite3.DatabaseError as exc:
                code = getattr(exc, "sqlite_errorcode", 0) & 0xff
                if code in (sqlite3.SQLITE_NOTADB, sqlite3.SQLITE_CORRUPT):
                    # The canonical Markdown can replace a corrupt index.
                    conn.close()
                    conn = None
                    break
                if code not in (sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED):
                    raise
            if conn.in_transaction:
                conn.rollback()
            if time.monotonic() >= deadline:
                raise sqlite3.OperationalError("index is busy during rebuild")
            time.sleep(0.02)
        yield
    finally:
        if conn is not None:
            conn.close()
