use crate::{
    Brain, Error, REPORT_NAMESPACE, Result, fs, markdown, retrieval,
    wire::{self, Profile},
};
use jiff::{
    ToSpan,
    civil::Date,
    tz::{Offset, TimeZone},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub struct DreamLock {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl DreamLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        let error = |message| Error::new("AgentBrainError", message);
        // This inode persists across PID-file generations.
        let guard_path = fs::suffixed(path, ".flock");
        fs::reject_symlink_chain(&guard_path, fs::parent(path)?)?;
        let _guard = fs::lock(&guard_path)?;
        for _ in 0..2 {
            if path.is_symlink() {
                return Err(error("unsafe dream lock"));
            }
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
            {
                Ok(mut file) => {
                    let created = (|| -> Result<_> {
                        write!(file, "{}", std::process::id())?;
                        file.sync_all()?;
                        fs::sync_dir(fs::parent(path)?)?;
                        Ok(file.metadata()?)
                    })();
                    return match created {
                        Ok(metadata) => Ok(Self {
                            path: path.to_owned(),
                            device: metadata.dev(),
                            inode: metadata.ino(),
                        }),
                        Err(error) => {
                            let _ = fs::unlink(path);
                            let _ = fs::parent(path).and_then(fs::sync_dir);
                            Err(error)
                        }
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let mut old = fs::open_read(path)?;
                    let mut text = String::new();
                    (&mut old)
                        .take(32)
                        .read_to_string(&mut text)
                        .map_err(|_| error("dream cycle lock is invalid or active"))?;
                    let pid = text
                        .trim()
                        .parse::<libc::pid_t>()
                        .ok()
                        .filter(|v| *v > 0)
                        .ok_or_else(|| error("dream cycle lock is invalid or active"))?;
                    // Signal zero tests whether the recorded process exists.
                    if unsafe { libc::kill(pid, 0) } == 0 {
                        return Err(error("dream cycle is already running"));
                    }
                    if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                        return Err(error("dream cycle lock is invalid or active"));
                    }
                    let current = match std::fs::symlink_metadata(path) {
                        Ok(current) => current,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.into()),
                    };
                    let checked = old.metadata()?;
                    if (checked.dev(), checked.ino()) != (current.dev(), current.ino()) {
                        continue;
                    }
                    fs::unlink(path)?;
                    fs::sync_dir(fs::parent(path)?)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(error("dream cycle lock is invalid or active"))
    }
}

impl Drop for DreamLock {
    fn drop(&mut self) {
        let Ok(_guard) = fs::lock(&fs::suffixed(&self.path, ".flock")) else {
            return;
        };
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == (self.device, self.inode))
            && fs::unlink(&self.path).is_ok()
        {
            let _ = fs::parent(&self.path).and_then(fs::sync_dir);
        }
    }
}

pub(crate) fn analyze(brain: &Brain, day: Date) -> Result<Value> {
    let parsed = brain.parsed()?;
    let documents: Vec<_> = parsed
        .iter()
        .filter(|p| p.tier == "tracked" && p.doc.field("type") != "dream-report")
        .collect();
    let ids: BTreeSet<_> = documents.iter().map(|p| p.doc.field("id")).collect();
    let slugs: BTreeMap<_, _> = documents
        .iter()
        .map(|p| (p.doc.field("slug"), p.doc.field("id")))
        .collect();
    let mut connected = BTreeSet::new();
    let mut backlinks: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    let mut broken = Vec::new();
    let mut n_links = 0;
    let mut normalized: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut facts: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let cutoff = day
        .checked_sub(brain.config()?.stale_after_days.days())
        .and_then(|day| Offset::UTC.to_timestamp(day.at(0, 0, 0, 0)))
        .map_err(|_| Error::validation("invalid maintenance day"))?;
    let mut stale = Vec::new();
    for p in &documents {
        let id = p.doc.field("id");
        for (kind, target, line) in markdown::links(&p.doc.body) {
            n_links += 1;
            connected.insert(id);
            if let Some(dest) = ids.get(target).or_else(|| slugs.get(target)) {
                connected.insert(*dest);
                backlinks.entry(*dest).or_default().insert(id);
            } else {
                broken.push((id, target, line, kind));
            }
        }
        for (subject, predicate, object, line) in markdown::facts(&p.doc.body) {
            facts
                .entry((subject, predicate))
                .or_default()
                .push((object, id, line));
        }
        normalized
            .entry(retrieval::compact(&markdown::fold(&p.doc.body)))
            .or_default()
            .push(id);
        if markdown::timestamp(p.doc.field("updated")).is_some_and(|stamp| stamp < cutoff) {
            stale.push(id);
        }
    }
    let duplicates: Vec<_> = normalized
        .into_values()
        .filter(|ids| ids.len() > 1)
        .map(|mut ids| {
            ids.sort();
            ids
        })
        .collect();
    let contradictions: Vec<_> = facts
        .into_iter()
        .filter_map(|((subject, predicate), mut facts)| {
            if facts
                .iter()
                .map(|(obj, _, _)| obj)
                .collect::<BTreeSet<_>>()
                .len()
                < 2
            {
                return None;
            }
            facts.sort_by_key(|(object, id, _)| (*object, *id));
            let evidence: Vec<_> = facts
                .into_iter()
                .map(|(object, id, line)| json!({"object":object,"page_id":id,"line":line}))
                .collect();
            Some(json!({"subject":subject,"predicate":predicate,"evidence":evidence}))
        })
        .collect();
    stale.sort();
    broken.sort_by_key(|(source, target, line, _)| (*source, *target, *line));
    let broken: Vec<_> = broken.into_iter().map(|(id,target,line,kind)| json!({"source_id":id,"target_ref":target,"line":line,"link_type":kind})).collect();
    Ok(
        json!({"validated":documents.len(),"pages":documents.len(),"links":n_links,"backlinks":backlinks,
        "broken_links":broken,"duplicate_candidates":duplicates,"contradictions":contradictions,"stale":stale,
        "orphans":ids.difference(&connected).collect::<Vec<_>>(),
        "review_required":!(broken.is_empty() && duplicates.is_empty() && contradictions.is_empty() && stale.is_empty())}),
    )
}

fn report(result: &Value, day: Date) -> Result<String> {
    let mut body = String::from(
        "# Daily synthesis\n\nFindings are proposals for human review. This report never edits ordinary memories.\n\n",
    );
    let summary = json!({"validated":result["validated"],"pages":result["pages"],"links":result["links"],"review_required":result["review_required"]});
    for (heading, value) in [
        ("Summary", &summary),
        ("Broken links", &result["broken_links"]),
        ("Duplicate candidates", &result["duplicate_candidates"]),
        ("Contradictions", &result["contradictions"]),
        ("Stale evidence", &result["stale"]),
        ("Orphans", &result["orphans"]),
        ("Backlinks", &result["backlinks"]),
    ] {
        if heading != "Summary" {
            body.push('\n');
        }
        body.push_str(&format!(
            "## {heading}\n\n```json\n{}\n```\n",
            wire::encode(value, Profile::Pretty)
        ));
    }
    let stamp = format!("{day}T00:00:00Z");
    let id = Uuid::new_v5(&REPORT_NAMESPACE, format!("dream:{day}").as_bytes()).to_string();
    let meta = json!({"id":id,"slug":format!("dream-{day}"),"title":format!("Dream cycle {day}"),"type":"dream-report",
        "created":stamp,"updated":stamp,"tags":["dream","maintenance"],"source":"dream","status":"active"});
    markdown::render(meta.as_object().unwrap(), &body)
}

pub fn run_dream(brain: &Brain, dry_run: bool) -> Result<Value> {
    brain.require_write()?;
    let _lock = DreamLock::acquire(&brain.control.join("dream.lock"))?;
    let _writer = brain.writer_lock()?;
    let started = brain.stamp();
    let day = TimeZone::UTC.to_datetime(brain.now()).date();
    if dry_run {
        let mut state = analyze(brain, day)?;
        state["dry_run"] = json!(true);
        state["integrity"] = json!("not_checked");
        return Ok(state);
    }
    if let Err(error) = brain.sync_locked(false) {
        if matches!(
            error.kind,
            "DatabaseError" | "OperationalError" | "IntegrityError"
        ) {
            brain.sync_locked(true)?;
        } else {
            return Err(error);
        }
    }
    let conn = brain.database(true)?;
    conn.execute("UPDATE runs SET finished=?,status='interrupted',summary=? WHERE kind='dream' AND status='running'",
        params![started,r#"{"error_type": "InterruptedRun"}"#])?;
    conn.execute(
        "INSERT INTO runs(kind,started,status,dry_run,summary) VALUES('dream',?,'running',0,'{}')",
        [started],
    )?;
    let id = conn.last_insert_rowid();
    drop(conn);
    let result = finish_dream(brain, day, id);
    if let Err(error) = &result
        && let Ok(conn) = brain.database(true)
    {
        let _ = conn.execute(
            "UPDATE runs SET finished=?,status='failed',summary=? WHERE id=?",
            params![
                brain.stamp(),
                wire::encode(&json!({"error_type":error.kind}), Profile::Line),
                id
            ],
        );
    }
    result
}

fn finish_dream(brain: &Brain, day: Date, id: i64) -> Result<Value> {
    let mut result = analyze(brain, day)?;
    result["dry_run"] = json!(false);
    let data = report(&result, day)?;
    brain.scan(data.as_bytes())?;
    let relative = format!("brain/reports/dream-{day}.md");
    let path = brain.root.join(&relative);
    fs::reject_symlink_chain(&path, &brain.root)?;
    if !path.exists() || fs::read(&path)? != data.as_bytes() {
        fs::atomic_write(&path, &data, 0o600)?;
    }
    brain.sync_locked(false)?;
    let conn = brain.database(true)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    let backup = brain.control.join(format!("backups/index-{day}.sqlite3"));
    let temporary = backup.with_extension("sqlite3.new");
    fs::reject_symlink_chain(&backup, &brain.control)?;
    fs::reject_symlink_chain(&temporary, &brain.control)?;
    if temporary.exists() {
        std::fs::remove_file(&temporary)?;
        fs::sync_dir(fs::parent(&temporary)?)?;
    }
    let mut target = Connection::open_with_flags(
        &temporary,
        rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    {
        let backup = rusqlite::backup::Backup::new(&conn, &mut target)?;
        backup.run_to_completion(100, std::time::Duration::from_millis(10), None)?;
    }
    drop(target);
    fs::open_read(&temporary)?.sync_all()?;
    std::fs::rename(&temporary, &backup)?;
    fs::sync_dir(fs::parent(&backup)?)?;
    result["integrity"] = json!(integrity);
    conn.execute(
        "UPDATE runs SET finished=?,status='ok',summary=? WHERE id=?",
        params![brain.stamp(), wire::encode(&result, Profile::Compact), id],
    )?;
    brain.audit(
        "dream",
        &fs::sha256(data),
        json!({"run_id":id,"report":relative}),
    )?;
    Ok(result)
}
