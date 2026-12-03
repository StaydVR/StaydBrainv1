use crate::{
    Error, Result, audit,
    config::{self, Config},
    db, fs,
    markdown::{self, Document},
    obsidian, retrieval, security,
    wire::{self, Profile},
};
use jiff::Timestamp;
use regex::Regex;
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use uuid::{Uuid, uuid};
use walkdir::WalkDir;

pub const REPORT_NAMESPACE: Uuid = uuid!("94ae4828-f167-4c8a-bca9-afddf142933f");
static SOURCE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap());

/// Sources for nondeterministic inputs. Implementations should provide fresh capture IDs.
pub trait Runtime: Send + Sync {
    fn now(&self) -> Timestamp;
    fn new_id(&self) -> Uuid;
}

struct SystemRuntime;
impl Runtime for SystemRuntime {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
    fn new_id(&self) -> Uuid {
        Uuid::new_v4()
    }
}

#[derive(Clone)]
pub struct Brain {
    pub(crate) root: PathBuf,
    pub(crate) control: PathBuf,
    pub(crate) brain_dir: PathBuf,
    pub(crate) db_path: PathBuf,
    runtime: Arc<dyn Runtime>,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureStatus {
    #[default]
    Active,
    PendingReview,
}
impl CaptureStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::PendingReview => "pending_review",
        }
    }
}

pub struct CaptureOptions<'a> {
    pub page_type: &'a str,
    pub tags: &'a [String],
    pub source: &'a str,
    pub page_id: Option<&'a str>,
    pub status: CaptureStatus,
}
impl Default for CaptureOptions<'_> {
    fn default() -> Self {
        Self {
            page_type: "note",
            tags: &[],
            source: "capture",
            page_id: None,
            status: CaptureStatus::Active,
        }
    }
}

pub(crate) struct Parsed {
    pub path: PathBuf,
    pub tier: &'static str,
    pub doc: Document,
    pub digest: String,
}
impl Parsed {
    pub fn relative(&self, root: &Path) -> &str {
        self.path.strip_prefix(root).unwrap().to_str().unwrap()
    }
    pub fn eligible(&self, root: &Path) -> bool {
        self.tier == "tracked"
            && matches!(
                self.relative(root).split('/').nth(1),
                Some("pages" | "sources" | "Journal" | "Meetings")
            )
    }
}

impl Brain {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::resolved(root.as_ref())?;
        let control = root.join(".agent-brain");
        Ok(Self {
            brain_dir: root.join("brain"),
            db_path: control.join("index.sqlite3"),
            root,
            control,
            runtime: Arc::new(SystemRuntime),
            read_only: false,
        })
    }

    pub fn with_runtime(mut self, runtime: Arc<dyn Runtime>) -> Self {
        self.runtime = runtime;
        self
    }

    /// Open the existing index without creating or upgrading persistent state.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn now(&self) -> Timestamp {
        self.runtime.now()
    }
    pub(crate) fn stamp(&self) -> String {
        self.now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    pub fn init(root: impl AsRef<Path>) -> Result<Self> {
        if root.as_ref().is_symlink() {
            return Err(Error::security("symlink"));
        }
        let brain = Self::new(root)?;
        std::fs::create_dir_all(&brain.root)?;
        for path in [
            ".agent-brain",
            "brain/pages",
            "brain/timeline",
            "brain/reports",
            "brain/sources",
            ".agent-brain/state",
            ".agent-brain/cache",
            ".agent-brain/quarantine",
            ".agent-brain/backups",
        ] {
            let dir = brain.root.join(path);
            fs::reject_symlink_chain(&dir, &brain.root)?;
            std::fs::create_dir_all(&dir)?;
            if dir.starts_with(&brain.control) {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let _writer = brain.writer_lock()?;
        for (path, data) in [
            ("config.toml", config::DEFAULT_CONFIG.to_owned()),
            ("state/sources.json", "{}\n".to_owned()),
            (
                "state/audit-head.json",
                wire::pretty_line(&json!({"seq":0,"event_hash":audit::GENESIS})),
            ),
        ] {
            let path = brain.control.join(path);
            fs::reject_symlink_chain(&path, &brain.control)?;
            if !path.exists() {
                fs::atomic_write(&path, data, 0o600)?;
            }
        }
        audit::initialize(&brain.control)?;
        obsidian::initialize(&brain.root)?;
        brain.database(true)?;
        Ok(brain)
    }

    pub fn config(&self) -> Result<Config> {
        Config::load(&self.root)
    }

    pub(crate) fn require(&self) -> Result<()> {
        if !self.brain_dir.is_dir() || !self.control.is_dir() {
            return Err(Error::validation("not an Agent Brain repository; run init"));
        }
        for dir in [&self.brain_dir, &self.control] {
            fs::reject_symlink_chain(dir, &self.root)?;
        }
        Ok(())
    }

    pub(crate) fn require_write(&self) -> Result<()> {
        if self.read_only {
            return Err(Error::new(
                "AgentBrainError",
                "writes disabled on this channel",
            ));
        }
        self.require()
    }

    pub(crate) fn writer_lock(&self) -> Result<std::fs::File> {
        self.require_write()?;
        fs::lock_directory(&self.control)
    }

    pub(crate) fn database(&self, initialize: bool) -> Result<db::IndexConnection> {
        fs::reject_symlink_chain(&self.db_path, &self.root)?;
        db::open_index(&self.db_path, initialize, self.read_only)
    }

    fn quarantine(&self, digest: &str, error: &Error) -> Result<()> {
        if !self.read_only {
            let target = self
                .control
                .join("quarantine")
                .join(format!("{digest}.json"));
            fs::reject_symlink_chain(&target, &self.control)?;
            fs::atomic_write(
                &target,
                wire::pretty_line(&json!({"sha256":digest,"reasons":error.reasons})),
                0o600,
            )?;
        }
        Ok(())
    }

    fn scan_with_limit(&self, bytes: &[u8], limit: usize) -> Result<String> {
        match security::scan(bytes, limit) {
            Ok(result) => Ok(result.digest),
            Err(error) => {
                self.quarantine(&fs::sha256(bytes), &error)?;
                Err(error)
            }
        }
    }

    pub(crate) fn scan(&self, bytes: &[u8]) -> Result<String> {
        self.scan_with_limit(bytes, self.config()?.max_ingest_bytes)
    }

    fn read_scanned(&self, path: &Path, limit: usize) -> Result<(Vec<u8>, String)> {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        let mut file = fs::open_read(path)?;
        let mut bytes = Vec::new();
        (&mut file).take(limit as u64).read_to_end(&mut bytes)?;
        let mut buffer = [0; 32 * 1024];
        let mut size = file.read(&mut buffer)?;
        if size == 0 {
            let digest = self.scan_with_limit(&bytes, limit)?;
            return Ok((bytes, digest));
        }
        // Oversized bytes never enter the parser or get retained. Read through
        // to EOF in fixed blocks solely to record the full input digest.
        let mut hash = Sha256::new();
        hash.update(bytes);
        while size != 0 {
            hash.update(&buffer[..size]);
            size = file.read(&mut buffer)?;
        }
        let error = Error::security("max_bytes_exceeded");
        self.quarantine(&format!("{:x}", hash.finalize()), &error)?;
        Err(error)
    }

    pub fn remember(
        &self,
        title: &str,
        content: &str,
        options: CaptureOptions<'_>,
    ) -> Result<Value> {
        let _writer = self.writer_lock()?;
        let now = self.stamp();
        let slug = markdown::slug(options.page_id.filter(|s| !s.is_empty()).unwrap_or(title))?;
        let relative = format!("pages/{slug}.md");
        let path = self.brain_dir.join(&relative);
        fs::reject_symlink_chain(&path, &self.brain_dir)?;
        if path.exists() {
            return Err(Error::validation("page slug already exists"));
        }
        let id = self.runtime.new_id().to_string();
        let tags: BTreeSet<_> = options.tags.iter().collect();
        let status = options.status.as_str();
        let meta = json!({"id":id,"slug":slug,"title":title,"type":options.page_type,"created":now,
            "updated":now,"tags":tags,"source":options.source,"status":status});
        let data = markdown::render(
            meta.as_object().unwrap(),
            &format!("{}\n", content.trim_end()),
        )?;
        let digest = self.scan(data.as_bytes())?;
        let (timeline, timeline_data) = self.timeline(&slug, title, &now)?;
        fs::atomic_write(&path, data, 0o600)?;
        fs::atomic_write(&timeline, timeline_data, 0o600)?;
        self.sync_locked(false)?;
        self.audit("remember", &digest, json!({"id":id,"slug":slug}))?;
        Ok(json!({"id":id,"slug":slug,"path":relative,"sha256":digest,"status":status}))
    }

    fn timeline(&self, slug: &str, title: &str, now: &str) -> Result<(PathBuf, Vec<u8>)> {
        let day = &now[..10];
        let path = self.brain_dir.join(format!("timeline/{day}.md"));
        fs::reject_symlink_chain(&path, &self.brain_dir)?;
        let entry = format!(
            "- {now} [[brain/pages/{slug}|{title}]] <!-- agent-brain:relationship=memory -->\n"
        );
        let data = if path.exists() {
            let mut data = fs::read(&path)?;
            data.extend_from_slice(entry.as_bytes());
            data
        } else {
            let id = Uuid::new_v5(&REPORT_NAMESPACE, format!("timeline:{day}").as_bytes());
            let meta = json!({"id":id.to_string(),"slug":format!("timeline-{day}"),"title":format!("Timeline {day}"),
                "type":"timeline","created":now,"updated":now});
            markdown::render(meta.as_object().unwrap(), &entry)?.into_bytes()
        };
        self.scan(&data)?;
        Ok((path, data))
    }

    pub(crate) fn audit(&self, action: &str, hash: &str, detail: Value) -> Result<()> {
        let entry = audit::append(&self.control, &self.stamp(), action, hash, detail)?;
        insert_audit(&*self.database(true)?, &entry)
    }

    pub fn register_source(&self, name: &str, source_root: &Path, tier: &str) -> Result<Value> {
        let _writer = self.writer_lock()?;
        if !matches!(tier, "tracked" | "cache") || !SOURCE_NAME.is_match(name) {
            return Err(Error::validation("invalid source name or tier"));
        }
        fs::reject_source_symlinks(source_root)?;
        let path = source_root.canonicalize()?;
        let allowed = self.config()?.allowlisted_roots;
        let base = allowed
            .iter()
            .find(|dir| path.starts_with(dir))
            .ok_or_else(|| Error::security("source_root_not_allowlisted"))?;
        fs::reject_symlink_chain(&path, base)?;
        let mut sources = config::load_sources(&self.root)?;
        sources.insert(name.to_owned(), json!({"root":path,"tier":tier}));
        config::save_sources(&self.root, sources)?;
        self.audit(
            "source.register",
            &fs::sha256(path.to_string_lossy().as_bytes()),
            json!({"name":name,"tier":tier}),
        )?;
        Ok(json!({"name":name,"root":path,"tier":tier}))
    }

    pub fn ingest(&self, source: &str, relative: &str) -> Result<Value> {
        let _writer = self.writer_lock()?;
        let relative = fs::safe_relative(relative)?;
        let sources = config::load_sources(&self.root)?;
        let info = sources
            .get(source)
            .ok_or_else(|| Error::validation("unknown source"))?;
        let dir = Path::new(info["root"].as_str().unwrap());
        let path = dir.join(&relative);
        fs::reject_symlink_chain(&path, Path::new("/"))?;
        let (data, digest) = self.read_scanned(&path, self.config()?.max_ingest_bytes)?;
        let doc = markdown::parse(fs::utf8(&data)?)?;
        let tier = info["tier"].as_str().unwrap();
        let base = if tier == "tracked" {
            self.brain_dir.join("sources")
        } else {
            self.control.join("cache")
        };
        let dest = base.join(fs::safe_relative(source)?).join(&relative);
        fs::reject_symlink_chain(&dest, &self.root)?;
        if dest
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("md"))
        {
            return Err(Error::validation("only Markdown sources are supported"));
        }
        fs::atomic_write(&dest, data, 0o600)?;
        self.database(true)?.execute("INSERT INTO source_checkpoints(source_id,source_path,content_hash,checked_at) VALUES(?,?,?,?)
             ON CONFLICT(source_id,source_path) DO UPDATE SET content_hash=excluded.content_hash,checked_at=excluded.checked_at",
             params![source,relative.to_string_lossy(),digest,self.stamp()])?;
        self.sync_locked(false)?;
        let id = doc.field("id");
        self.audit(
            "source.ingest",
            &digest,
            json!({"source":source,"id":id,"tier":tier}),
        )?;
        Ok(json!({"source":source,"id":id,"slug":doc.field("slug"),"tier":tier,"sha256":digest}))
    }

    pub(crate) fn documents(&self) -> Result<Vec<(PathBuf, &'static str)>> {
        let mut result = Vec::new();
        for (base, tier) in [
            (self.brain_dir.clone(), "tracked"),
            (self.control.join("cache"), "cache"),
        ] {
            fs::reject_symlink_chain(&base, &self.root)?;
            if !base.exists() {
                continue;
            }
            let mut paths = Vec::new();
            for entry in WalkDir::new(&base).follow_root_links(false) {
                let entry =
                    entry.map_err(|_| Error::validation("cannot enumerate canonical content"))?;
                if entry.path().extension().is_some_and(|v| v == "md") {
                    fs::reject_symlink_chain(entry.path(), &self.root)?;
                    if entry.file_type().is_file() {
                        if entry
                            .path()
                            .strip_prefix(&self.root)
                            .unwrap()
                            .to_str()
                            .is_none()
                        {
                            return Err(Error::security("unsafe_path"));
                        }
                        paths.push(entry.into_path());
                    }
                }
            }
            paths.sort();
            result.extend(paths.into_iter().map(|path| (path, tier)));
        }
        Ok(result)
    }

    pub(crate) fn parsed(&self) -> Result<Vec<Parsed>> {
        let mut ids = HashSet::new();
        let mut slugs = HashSet::new();
        let mut result = Vec::new();
        let documents = self.documents()?;
        if documents.is_empty() {
            return Ok(result);
        }
        let limit = self.config()?.max_ingest_bytes;
        for (path, tier) in documents {
            let (data, digest) = self.read_scanned(&path, limit)?;
            let doc = markdown::parse(fs::utf8(&data)?)?;
            if !ids.insert(doc.field("id").to_owned())
                || !slugs.insert(doc.field("slug").to_owned())
            {
                return Err(Error::validation("duplicate document id, slug, or path"));
            }
            result.push(Parsed {
                path,
                tier,
                doc,
                digest,
            });
        }
        Ok(result)
    }

    fn populate(&self, conn: &mut Connection, parsed: &[Parsed], rebuild: bool) -> Result<()> {
        let ids: HashSet<_> = parsed.iter().map(|p| p.doc.field("id")).collect();
        let slugs: BTreeMap<_, _> = parsed
            .iter()
            .map(|p| (p.doc.field("slug"), p.doc.field("id")))
            .collect();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE pages SET deleted=1", [])?;
        for p in parsed {
            let d = &p.doc;
            tx.execute("INSERT INTO pages(id,slug,path,title,type,created,updated,body,content_hash,storage_tier,indexed_at,deleted)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET slug=excluded.slug,path=excluded.path,
                title=excluded.title,type=excluded.type,created=excluded.created,updated=excluded.updated,body=excluded.body,
                content_hash=excluded.content_hash,storage_tier=excluded.storage_tier,indexed_at=excluded.indexed_at,deleted=excluded.deleted",
                params![d.field("id"),d.field("slug"),p.relative(&self.root),d.field("title"),d.field("type"),d.field("created"),
                    d.field("updated"),d.body,p.digest,p.tier,self.stamp(),!d.active()])?;
        }
        tx.execute_batch(
            "DELETE FROM pages_fts; DELETE FROM chunks_fts; DELETE FROM chunks;
            DELETE FROM vocabulary; DELETE FROM links; DELETE FROM facts;",
        )?;
        for p in parsed.iter().filter(|p| p.doc.active()) {
            let d = &p.doc;
            let (id, slug, title) = (d.field("id"), d.field("slug"), d.field("title"));
            if p.eligible(&self.root) {
                tx.execute(
                    "INSERT INTO pages_fts(page_id,slug,title,body) VALUES(?,?,?,?)",
                    params![id, slug, title, d.body],
                )?;
                for (ordinal, c) in markdown::chunks(&d.body).iter().enumerate() {
                    let cid = chunk_id(id, ordinal, c);
                    tx.execute("INSERT INTO chunks(id,page_id,heading,heading_line,start_line,end_line,body) VALUES(?,?,?,?,?,?,?)",
                        params![cid,id,c.heading,c.heading_line,c.start_line,c.end_line,c.body])?;
                    tx.execute("INSERT INTO chunks_fts(chunk_id,page_id,slug,title,heading,body) VALUES(?,?,?,?,?,?)",
                        params![cid,id,slug,title,c.heading,c.body])?;
                }
            }
            for (kind, target, line) in markdown::links(&d.body) {
                let target_id = ids.get(target).or_else(|| slugs.get(target));
                tx.execute("INSERT INTO links(source_id,target_ref,target_id,link_type,line) VALUES(?,?,?,?,?)",
                    params![id,target,target_id,kind,line])?;
            }
            for (subject, predicate, object, line) in markdown::facts(&d.body) {
                tx.execute(
                    "INSERT INTO facts(page_id,subject,predicate,object,line) VALUES(?,?,?,?,?)",
                    params![id, subject, predicate, object, line],
                )?;
            }
        }
        for (term, frequency) in self.vocabulary(parsed) {
            tx.execute(
                "INSERT INTO vocabulary(term,document_frequency) VALUES(?,?)",
                params![term, frequency],
            )?;
        }
        if rebuild {
            let state = audit::verify(&self.control)?;
            for entry in state["entries"].as_array().unwrap() {
                insert_audit(&tx, entry)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn vocabulary(&self, parsed: &[Parsed]) -> BTreeMap<String, i64> {
        retrieval::vocabulary(
            parsed
                .iter()
                .filter(|p| p.doc.active() && p.eligible(&self.root))
                .map(|p| {
                    format!(
                        "{} {} {}",
                        p.doc.field("slug").replace('-', " "),
                        p.doc.field("title"),
                        p.doc.body
                    )
                }),
        )
    }

    pub fn sync(&self, rebuild: bool) -> Result<Value> {
        let _writer = self.writer_lock()?;
        self.sync_locked(rebuild)
    }

    pub(crate) fn sync_locked(&self, rebuild: bool) -> Result<Value> {
        let (indexed, deleted) = if rebuild {
            let indexed = db::rebuild(&self.db_path, |conn| {
                let parsed = self.parsed()?;
                self.populate(conn, &parsed, true)?;
                Ok(parsed.len())
            })?;
            (indexed, 0)
        } else {
            let parsed = self.parsed()?;
            let mut conn = self.database(true)?;
            self.populate(&mut conn, &parsed, false)?;
            let deleted =
                conn.query_row("SELECT count(*) FROM pages WHERE deleted=1", [], |r| {
                    r.get::<_, i64>(0)
                })?;
            (parsed.len(), deleted)
        };
        Ok(json!({"indexed":indexed,"deleted":deleted}))
    }

    pub fn rebuild(&self) -> Result<Value> {
        self.sync(true)
    }

    pub fn status(&self) -> Result<Value> {
        self.require()?;
        let conn = self.database(false)?;
        let pages: i64 = conn.query_row("SELECT count(*) FROM pages WHERE deleted=0", [], |r| {
            r.get(0)
        })?;
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        Ok(json!({"pages":pages,"integrity":integrity,"root":self.root}))
    }

    pub fn obsidian_status(&self) -> Value {
        obsidian::inspect(&self.root)
    }

    pub fn canonical_hashes(&self) -> Result<BTreeMap<PathBuf, String>> {
        self.require()?;
        self.documents()?
            .into_iter()
            .filter(|(p, t)| {
                *t == "tracked"
                    && !p
                        .strip_prefix(&self.brain_dir)
                        .unwrap()
                        .iter()
                        .any(|part| part == "reports")
            })
            .map(|(p, _)| {
                Ok((
                    p.strip_prefix(&self.root).unwrap().to_owned(),
                    fs::sha256(fs::read(&p)?),
                ))
            })
            .collect()
    }

    pub fn quarantine_list(&self) -> Result<Value> {
        self.require()?;
        let dir = self.control.join("quarantine");
        fs::reject_symlink_chain(&dir, &self.root)?;
        if !dir.exists() {
            return Ok(json!([]));
        }
        let mut paths: Vec<_> = std::fs::read_dir(&dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        paths.sort();
        let mut records = Vec::new();
        for path in paths
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
        {
            fs::reject_symlink_chain(&path, &self.root)?;
            let value: Value = serde_json::from_slice(&fs::read(&path)?)
                .map_err(|_| Error::validation("corrupted quarantine metadata"))?;
            if value.as_object().is_none_or(|v| {
                v.len() != 2 || !v.contains_key("sha256") || !v.contains_key("reasons")
            }) {
                return Err(Error::validation("corrupted quarantine metadata"));
            }
            records.push(value);
        }
        Ok(json!(records))
    }
}

pub(crate) fn chunk_id(id: &str, ordinal: usize, c: &markdown::Chunk<'_>) -> String {
    format!("{id}:{}:{}-{}", ordinal + 1, c.start_line, c.end_line)
}

fn insert_audit(conn: &Connection, entry: &Value) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO audit(seq,at,action,object_hash,detail,prev_hash,event_hash) VALUES(?,?,?,?,?,?,?)",
        params![entry["seq"].as_i64(),entry["at"].as_str(),entry["action"].as_str(),entry["object_hash"].as_str(),
            wire::encode(&entry["detail"],Profile::Compact),entry["prev_hash"].as_str(),entry["event_hash"].as_str()])?;
    Ok(())
}
