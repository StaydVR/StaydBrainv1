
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
