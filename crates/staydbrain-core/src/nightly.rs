use crate::{
    Brain, Error, REPORT_NAMESPACE, Result,
    config::Config,
    dream::{self, DreamLock},
    fs,
    markdown::{self, Document},
    wire::{self, Profile},
};
use jiff::{Timestamp, ToSpan, civil::Date, tz::Offset};
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairPolicy {
    #[default]
    Standalone,
    TagGated,
}

impl RepairPolicy {
    fn permits(self, doc: &Document) -> bool {
        self == Self::Standalone
            || doc
                .meta
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|tags| tags.iter().any(|tag| tag == "maintenance-safe"))
    }
}

#[derive(Debug, Clone)]
pub struct Meeting {
    pub key: String,
    pub title: String,
    pub summary: String,
    pub decisions: Vec<String>,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VerifiedFact {
    pub slug: String,
    pub expected_sha256: String,
    pub old: String,
    pub new: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub journal: String,
    pub meetings: Vec<Meeting>,
    pub current_work: Vec<String>,
    pub decisions: Vec<String>,
    pub verified_facts: Vec<VerifiedFact>,
}

pub trait SourceAdapter {
    fn collect(&self, day: Date) -> Result<Snapshot>;
}

pub struct FakeOpsAdapter;
impl SourceAdapter for FakeOpsAdapter {
    fn collect(&self, _day: Date) -> Result<Snapshot> {
        Ok(Snapshot {
            journal: "Synthetic Harbor Cottage inspection completed.".into(),
            meetings: vec![Meeting {
                key: "inspection".into(),
                title: "Synthetic operations review".into(),
                summary: "Reviewed fake inspection checklist.".into(),
                decisions: vec!["Replace the mock filter.".into()],
                actions: vec!["Demo operator to check the mock stockroom.".into()],
            }],
            current_work: vec!["Harbor Cottage: mock filter replacement pending.".into()],
            decisions: vec!["Use the synthetic inspection checklist.".into()],
            ..Snapshot::default()
        })
    }
}

pub fn next_run(config: &Config, now: Timestamp) -> Result<Timestamp> {
    let zone = &config.nightly_timezone;
    let day = zone.to_datetime(now).date();
    let invalid = |_| Error::validation("cannot resolve schedule");
    for offset in 0..3 {
        let wall = day
            .checked_add(offset.days())
            .map_err(invalid)?
            .to_datetime(config.nightly_time);
        // Compatible disambiguation mirrors Python's fold=0 and advances through gaps.
        let candidate = zone
            .to_ambiguous_timestamp(wall)
            .compatible()
            .map_err(invalid)?;
        if candidate > now {
            return Ok(candidate);
        }
    }
    Err(Error::validation("cannot resolve schedule"))
}

static MEETING_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(person|people|contact|operator|owner|employee|guest|money|price|cost|payment|salary|budget|invoice|revenue|financial|bank|legal|contract|tax|taxes|law|liability)\b|[$€£]"
).unwrap()
});

fn stage(
    brain: &Brain,
    relative: &str,
    title: &str,
    body: &str,
    day: Date,
    kind: &str,
) -> Result<(PathBuf, String)> {
    let path = brain.brain_dir.join(fs::safe_relative(relative)?);
    fs::reject_symlink_chain(&path, &brain.brain_dir)?;
    let stamp = format!("{day}T00:00:00Z");
    let id = Uuid::new_v5(&REPORT_NAMESPACE, format!("nightly:{relative}").as_bytes()).to_string();
    let mut meta = json!({"id":id,"slug":format!("ops-{}",markdown::slug(relative)?),"title":title,"type":kind,
        "created":stamp,"updated":stamp,"source":"ops-adapter","status":"active"});
    if path.exists() {
        let old = markdown::parse(&fs::read_text(&path)?)?;
        if old.field("id") != id {
            return Err(Error::validation(
                "nightly output collides with unmanaged page",
            ));
        }
        meta["created"] = json!(old.field("created"));
    }
    let data = markdown::render(meta.as_object().unwrap(), &format!("{}\n", body.trim_end()))?;
    brain.scan(data.as_bytes())?;
    Ok((path, data))
}

fn commit(brain: &Brain, staged: &[(PathBuf, String)]) -> Result<()> {
    for (path, data) in staged {
        fs::reject_symlink_chain(path, &brain.brain_dir)?;
        brain.scan(data.as_bytes())?;
    }
    for (path, data) in staged {
        if !path.exists() || fs::read(path)? != data.as_bytes() {
            fs::atomic_write(path, data, 0o600)?;
            brain.audit(
                "nightly-write",
                &fs::sha256(data),
                json!({"path":path.strip_prefix(&brain.brain_dir).unwrap()}),
            )?;
        }
    }
    brain.sync_locked(false)?;
    Ok(())
}

fn bullets(items: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    items
        .into_iter()
        .map(|item| format!("- {}", item.as_ref()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn nightly_sync(
    brain: &Brain,
    adapters: &[&dyn SourceAdapter],
    day: Date,
) -> Result<Vec<VerifiedFact>> {
    brain.require_write()?;
    let snapshots = adapters
        .iter()
        .map(|a| a.collect(day))
        .collect::<Result<Vec<_>>>()?;
    let _writer = brain.writer_lock()?;
    let journal = snapshots
        .iter()
        .map(|s| s.journal.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut staged = vec![stage(
        brain,
        &format!("Journal/{day}.md"),
        &format!("Journal {day}"),
        &journal,
        day,
        "ops-sync",
    )?];
    let mut seen = HashSet::new();
    for (i, snapshot) in snapshots.iter().enumerate() {
        for meeting in &snapshot.meetings {
            if !MEETING_KEY.is_match(&meeting.key) {
                return Err(Error::validation("unsafe meeting key"));
            }
            if !seen.insert((i, &meeting.key)) {
                return Err(Error::validation("duplicate meeting key"));
            }
            let data = format!(
                "{}\n\n## Decisions\n{}\n\n## Action items\n{}",
                meeting.summary,
                bullets(&meeting.decisions),
                bullets(&meeting.actions)
            );
            let relative = format!(
                "Meetings/{}/{day}-{i}-{}.md",
                day.strftime("%Y/%m"),
                meeting.key
            );
            staged.push(stage(
                brain,
                &relative,
                &meeting.title,
                &data,
                day,
                "ops-sync",
            )?);
        }
    }
    for (title, work) in [("Current Work", true), ("Decision History", false)] {
        let relative = format!("pages/{title}.md");
        let path = brain.brain_dir.join(&relative);
        fs::reject_symlink_chain(&path, &brain.brain_dir)?;
        let mut prefix = String::new();
        if path.exists() {
            let old = markdown::parse(&fs::read_text(&path)?)?;
            let heading = format!("## {day}\n");
            if !old.body.starts_with(&heading) {
                prefix = old
                    .body
                    .split_once(&format!("\n{heading}"))
                    .map_or(old.body.as_str(), |(before, _)| before)
                    .trim_end()
                    .to_owned();
            }
        }
        let items = snapshots
            .iter()
            .flat_map(|s| if work { &s.current_work } else { &s.decisions });
        let body = format!("{prefix}\n## {day}\n{}", bullets(items));
        staged.push(stage(brain, &relative, title, &body, day, "ops-sync")?);
    }
    let fresh: HashSet<_> = staged.iter().map(|(p, _)| p.clone()).collect();
    let cutoff = Offset::UTC
        .to_timestamp(
            day.checked_sub(brain.config()?.stale_after_days.days())
                .map_err(|_| Error::validation("invalid maintenance day"))?
                .at(0, 0, 0, 0),
        )
        .map_err(|_| Error::validation("invalid maintenance day"))?;
    for mut p in brain.parsed()? {
        if !fresh.contains(&p.path)
            && p.tier == "tracked"
            && p.doc.field("status") == "active"
            && p.doc.field("type") != "dream-report"
            && markdown::timestamp(p.doc.field("updated")).is_some_and(|t| t < cutoff)
        {
            p.doc
                .meta
                .insert("status".to_owned(), json!("pending_review"));
            staged.push((p.path, markdown::render(&p.doc.meta, &p.doc.body)?));
        }
    }
    commit(brain, &staged)?;
    Ok(snapshots
        .into_iter()
        .flat_map(|s| s.verified_facts)
        .collect())
}

pub fn repair_easy(
    brain: &Brain,
    verified: &[VerifiedFact],
    policy: RepairPolicy,
) -> Result<Value> {
    brain.require_write()?;
    let _writer = brain.writer_lock()?;
    let documents: Vec<_> = brain
        .parsed()?
        .into_iter()
        .filter(|p| {
            p.tier == "tracked" && !matches!(p.doc.field("type"), "dream-report" | "ops-sync")
        })
        .collect();
    let slugs: HashSet<_> = documents.iter().map(|p| p.doc.field("slug")).collect();
    let mut safely_named: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut rendered = Vec::new();
    let mut unsluggable = false;
    for p in &documents {
        let text = markdown::render(&p.doc.meta, &p.doc.body)?;
        match markdown::slug(p.doc.field("title")) {
            Ok(name) if !SENSITIVE.is_match(&text) && policy.permits(&p.doc) => {
                safely_named
                    .entry(name)
                    .or_default()
                    .push(p.doc.field("slug"));
            }
            Err(_) => unsluggable = true,
            _ => {}
        }
        rendered.push(text);
    }
    let mut changed = Vec::new();
    let mut review = Vec::new();
    let mut staged = Vec::new();
    let mut bodies = HashSet::new();
    for (p, text) in documents.iter().zip(rendered) {
        let slug = p.doc.field("slug");
        let reason = if SENSITIVE.is_match(&text) {
            Some("sensitive-domain")
        } else if !policy.permits(&p.doc) {
            Some("unclassified-domain")
        } else {
            None
        };
        if let Some(reason) = reason {
            review.push(json!({"slug":slug,"reason":reason}));
            continue;
        }
        if unsluggable
            && markdown::LINK
                .captures_iter(&p.doc.body)
                .any(|link| !slugs.contains(&link["destination"]))
        {
            return Err(Error::validation("title cannot produce a safe slug"));
        }
        let mut body = markdown::LINK
            .replace_all(&p.doc.body, |captures: &Captures<'_>| {
                let target = &captures["destination"];
                if !slugs.contains(target)
                    && let Some(candidates) = safely_named.get(target)
                    && let [replacement] = candidates.as_slice()
                {
                    return captures[0].replacen(
                        &format!("[[{target}"),
                        &format!("[[{replacement}"),
                        1,
                    );
                }
                captures[0].to_owned()
            })
            .into_owned();
        for fact in verified.iter().filter(|f| f.slug == slug) {
            brain.scan(format!("{}{}{}", fact.old, fact.new, fact.evidence).as_bytes())?;
            if SENSITIVE.is_match(&format!("{} {} {}", fact.old, fact.new, fact.evidence)) {
                review.push(json!({"slug":slug,"reason":"sensitive-verification"}));
                continue;
            }
            if fact.expected_sha256 == p.digest
                && !fact.evidence.trim().is_empty()
                && !fact.old.is_empty()
                && body.matches(&fact.old).count() == 1
            {
                body = body.replacen(&fact.old, &fact.new, 1);
            }
        }
        let mut meta = p.doc.meta.clone();
        if !bodies.insert(body.clone()) && !body.trim().is_empty() {
            meta.insert("status".into(), json!("pending_review"));
        }
        let data = markdown::render(&meta, &body)?;
        if data != text {
            changed.push(slug);
            staged.push((p.path.clone(), data));
        }
    }
    commit(brain, &staged)?;
    Ok(json!({"applied":changed,"human_review":review}))
}

pub fn run_nightly(
    brain: &Brain,
    adapters: &[&dyn SourceAdapter],
    day: Option<Date>,
    policy: RepairPolicy,
) -> Result<Value> {
    brain.require_write()?;
    let day = match day {
        Some(day) => day,
        None => brain
            .config()?
            .nightly_timezone
            .to_datetime(brain.now())
            .date(),
    };
    let lock_path = brain.control.join("nightly.lock");
    fs::reject_symlink_chain(&lock_path, Path::new(&brain.control))?;
    let _lock = DreamLock::acquire(&lock_path)?;
    let verified = nightly_sync(brain, adapters, day)?;
    let before = dream::analyze(brain, day)?;
    let repairs = repair_easy(brain, &verified, policy)?;
    let data = wire::encode(
        &json!({"contradictions":before["contradictions"],"applied":repairs["applied"],
        "human_review":repairs["human_review"]}),
        Profile::Pretty,
    );
    let report = stage(
        brain,
        &format!("reports/contradictions-{day}.md"),
        &format!("Contradictions {day}"),
        &data,
        day,
        "dream-report",
    )?;
    {
        let _writer = brain.writer_lock()?;
        commit(brain, &[report])?;
    }
    Ok(json!({"day":day.to_string(),"repairs":repairs,"dream":dream::run_dream(brain,false)?}))
}
