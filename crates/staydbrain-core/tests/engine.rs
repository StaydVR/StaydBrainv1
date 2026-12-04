use jiff::{Timestamp, civil::Date};
use serde_json::{Value, json};
use staydbrain_core::{
    Brain, CaptureOptions, FakeOpsAdapter, Meeting, RepairPolicy, Result, Runtime, Snapshot,
    SourceAdapter, VerifiedFact, audit, db, dream::run_dream, fs, markdown, next_run, nightly_sync,
    repair_easy, run_nightly, security,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use uuid::Uuid;

struct Fixed {
    instant: Timestamp,
    count: AtomicUsize,
}

impl Runtime for Fixed {
    fn now(&self) -> Timestamp {
        self.instant
    }
    fn new_id(&self) -> Uuid {
        Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            self.count
                .fetch_add(1, Ordering::Relaxed)
                .to_string()
                .as_bytes(),
        )
    }
}

fn fixture() -> (tempfile::TempDir, Brain) {
    let temp = tempfile::tempdir().unwrap();
    let brain = Brain::init(temp.path())
        .unwrap()
        .with_runtime(Arc::new(Fixed {
            instant: "2026-11-16T00:30:00Z".parse().unwrap(),
            count: 0.into(),
        }));
    (temp, brain)
}

fn date(d: &str) -> Date {
    d.parse().unwrap()
}
fn text(brain: &Brain, rel: &str) -> String {
    fs::read_text(&brain.root().join("brain").join(rel)).unwrap()
}
fn remember(brain: &Brain, title: &str, body: &str) -> Value {
    brain
        .remember(title, body, CaptureOptions::default())
        .unwrap()
}

#[test]
fn init_uuid_slug_schema_and_sqlite_hardening() {
    let (temp, _) = fixture();
    let brain = Brain::new(temp.path()).unwrap();
    let captured = brain
        .remember(
            "Readable title",
            "Synthetic durable content.",
            CaptureOptions {
                page_id: Some("distinct-safe-slug"),
                ..CaptureOptions::default()
            },
        )
        .unwrap();
    let id = Uuid::parse_str(captured["id"].as_str().unwrap()).unwrap();
    assert_eq!(id.get_version_num(), 4);
    assert_eq!(captured["slug"], "distinct-safe-slug");
    let path = brain.root().join("brain/pages/distinct-safe-slug.md");
    let doc = markdown::parse(&fs::read_text(&path).unwrap()).unwrap();
    assert_eq!(doc.field("id"), id.to_string());
    let path = brain.root().join(".agent-brain/index.sqlite3");
    let conn = db::connect(&path, false).unwrap();
    for (key, expected) in [
        ("foreign_keys", 1),
        ("busy_timeout", 5000),
        ("trusted_schema", 0),
        ("synchronous", 2),
        ("user_version", 2),
    ] {
        assert_eq!(
            conn.pragma_query_value(None, key, |r| r.get::<_, i64>(0))
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    assert!(!rusqlite::version().is_empty());
    assert!(
        conn.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| r
            .get::<_, bool>(0))
            .unwrap()
    );
    for name in [
        "pages",
        "pages_fts",
        "chunks",
        "chunks_fts",
        "links",
        "facts",
        "runs",
        "audit",
    ] {
        assert!(
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?)",
                [name],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
    }
}

#[test]
fn strict_frontmatter_uuid_slug_and_links() {
    let (_temp, brain) = fixture();
    remember(
        &brain,
        "Alpha",
        "See [[brain/pages/beta|Beta]] <!-- agent-brain:relationship=depends-on -->, [[brain/pages/gamma.md|Gamma]], [[delta]], and legacy [[blocks:epsilon]].",
    );
    let raw = text(&brain, "pages/alpha.md");
    let doc = markdown::parse(&raw).unwrap();
    assert_eq!(
        markdown::links(&doc.body),
        vec![
            ("depends-on", "beta", 1),
            ("related", "gamma", 1),
            ("related", "delta", 1),
            ("blocks", "epsilon", 1)
        ]
    );
    for malformed in [
        raw.replace("type: note", "unexpected: value"),
        raw.replace("slug: alpha", "slug: alpha\nslug: duplicate"),
        raw.replace(doc.field("id"), "alpha"),
        raw.replace("---\n", "---\r\n"),
        raw.replace("slug: alpha", "slug: ../escape"),
    ] {
        assert!(markdown::parse(&malformed).is_err());
    }
    let mut meta = doc.meta;
    meta.insert("updated".into(), json!("not-a-date"));
    assert!(markdown::render(&meta, "body").is_err());
}

#[test]
fn pii_binary_and_size_boundaries() {
    let vectors: Vec<(&[u8], &str)> = vec![
        (b"example@example.invalid", "pii_email"),
        (b"111-22-3333", "pii_ssn"),
        (b"(212) 555-0199", "pii_phone"),
        (b"4111 1111 1111 1111", "pii_credit_card"),
        (b"safe\0unsafe", "nul_byte"),
        (b"\xff\xfe", "invalid_utf8"),
    ];
    for (bytes, reason) in vectors {
        assert!(
            security::scan(bytes, 1024)
                .unwrap_err()
                .reasons
                .contains(&reason.to_owned())
        );
    }
    assert!(security::scan(b"id: 123e4567-e89b-12d3-a456-426614174000", 1024).is_ok());
    assert_eq!(
        security::scan(b"ninebytes", 8).unwrap_err().reasons,
        ["max_bytes_exceeded"]
    );
    // Python's byte-based checksum accepts some conventional Luhn candidates.
    assert!(security::scan(b"4992 7398 7160 0108", 1024).is_ok());
}

#[test]
fn audit_hash_chain_detects_entry_tamper_and_tail_truncation() {
    let (_temp, brain) = fixture();
    remember(&brain, "One", "Synthetic first item.");
    remember(&brain, "Two", "Synthetic second item.");
    let control = brain.root().join(".agent-brain");
    assert_eq!(
        audit::verify(&control).unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let path = control.join("audit.jsonl");
    let data = fs::read_text(&path).unwrap();
    fs::atomic_write(
        &path,
        data.replacen("\"action\":\"remember\"", "\"action\":\"remembfr\"", 1),
        0o600,
    )
    .unwrap();
    assert!(audit::verify(&control).is_err());
    fs::atomic_write(&path, format!("{}\n", data.lines().next().unwrap()), 0o600).unwrap();
    assert!(audit::verify(&control).is_err());
    fs::atomic_write(&path, data, 0o600).unwrap();
    assert!(audit::verify(&control).is_ok());
}

#[test]
fn atomic_write_modes_replace_and_durable_append() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/file");
    fs::atomic_write(&path, b"durable", 0o600).unwrap();
    let old = fs::open_read(&path).unwrap();
    fs::atomic_write(&path, b"replacement", 0o600).unwrap();
    assert_ne!(
        old.metadata().unwrap().ino(),
        path.metadata().unwrap().ino()
    );
    fs::append_durable(&path, b"\nappend").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"replacement\nappend");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn concurrent_captures_keep_canonical_timeline_index_and_audit() {
    let (_temp, brain) = fixture();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let brain = &brain;
                scope.spawn(move || {
                    remember(brain, &format!("Synthetic item {i}"), "Appended evidence.")
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    });
    assert_eq!(brain.status().unwrap()["pages"], 9);
    assert_eq!(
        text(&brain, "timeline/2026-11-16.md")
            .matches("<!-- agent-brain:relationship=memory -->")
            .count(),
        8
    );
    assert_eq!(
        audit::verify(&brain.root().join(".agent-brain")).unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    assert_eq!(brain.doctor()["ok"], true);
}

#[test]
fn schedule_dst_gap_fold_and_exact_instant() {
    let (_temp, brain) = fixture();
    let mut config = brain.config().unwrap();
    assert_eq!(config.nightly_time.to_string(), "04:00:00");
    assert_eq!(config.nightly_timezone_name, "America/New_York");
    let check = |config: &_, now: &str, expected: &str| {
        assert_eq!(
            next_run(config, now.parse().unwrap()).unwrap(),
            expected.parse::<Timestamp>().unwrap()
        );
    };
    check(&config, "2026-11-15T00:00:00Z", "2026-11-15T09:00:00Z");
    config.nightly_time = "02:30:00".parse().unwrap();
    check(&config, "2026-03-08T00:00:00Z", "2026-03-08T07:30:00Z");
    config.nightly_time = "01:30:00".parse().unwrap();
    check(&config, "2026-11-01T00:00:00Z", "2026-11-01T05:30:00Z");
    check(&config, "2026-11-01T05:30:00Z", "2026-11-02T06:30:00Z");
}

struct Adapter(Snapshot);
impl SourceAdapter for Adapter {
    fn collect(&self, _: Date) -> Result<Snapshot> {
        Ok(self.0.clone())
    }
}

#[test]
fn nightly_is_idempotent_for_day_and_preserves_backfill_prefix_only() {
    let (_temp, brain) = fixture();
    let old = remember(&brain, "Old checklist", "Synthetic stale checklist.");
    let path = brain
        .root()
        .join("brain")
        .join(old["path"].as_str().unwrap());
    let doc = fs::read_text(&path)
        .unwrap()
        .replace("2026-11-16T00:30:00Z", "2020-01-01T00:00:00Z");
    fs::atomic_write(&path, doc, 0o600).unwrap();
    let day = date("2026-11-15");
    let first = run_nightly(
        &brain,
        &[&FakeOpsAdapter],
        Some(day),
        RepairPolicy::Standalone,
    )
    .unwrap();
    assert_eq!(first["dream"]["integrity"], "ok");
    assert!(text(&brain, "Journal/2026-11-15.md").contains("inspection completed"));
    let meeting = text(&brain, "Meetings/2026/11/2026-11-15-0-inspection.md");
    assert!(meeting.contains("## Decisions") && meeting.contains("## Action items"));
    assert!(text(&brain, "pages/old-checklist.md").contains("status: pending_review"));
    let initial = brain.canonical_hashes().unwrap();
    run_nightly(
        &brain,
        &[&FakeOpsAdapter],
        Some(day),
        RepairPolicy::Standalone,
    )
    .unwrap();
    assert_eq!(initial, brain.canonical_hashes().unwrap());
    assert!(!brain.search("mock filter", 10).unwrap().is_empty());
    assert!(
        brain
            .root()
            .join("brain/reports/contradictions-2026-11-15.md")
            .exists()
    );
    assert!(
        brain
            .root()
            .join("brain/reports/dream-2026-11-16.md")
            .exists()
    );

    let later = date("2026-11-16");
    nightly_sync(&brain, &[&FakeOpsAdapter], later).unwrap();
    for page in ["pages/Current Work.md", "pages/Decision History.md"] {
        assert!(text(&brain, page).contains("## 2026-11-16"));
    }
    nightly_sync(&brain, &[&FakeOpsAdapter], day).unwrap();
    for page in ["pages/Current Work.md", "pages/Decision History.md"] {
        let body = text(&brain, page);
        assert!(body.contains("## 2026-11-15"));
        assert!(!body.contains("## 2026-11-16"));
    }
    // A Journal file can exist after sync and before repairs, reports, or dream.
    nightly_sync(&brain, &[&FakeOpsAdapter], date("2026-11-17")).unwrap();
    assert!(brain.root().join("brain/Journal/2026-11-17.md").exists());
    assert!(
        !brain
            .root()
            .join("brain/reports/contradictions-2026-11-17.md")
            .exists()
    );
}

#[test]
fn nightly_rejects_unsafe_batch_meetings_collisions_and_symlink() {
    let (_temp, brain) = fixture();
    let day = date("2026-11-15");
    let meeting = |key: &str| Meeting {
        key: key.into(),
        title: "Fake".into(),
        summary: "Fake.".into(),
        decisions: vec![],
        actions: vec![],
    };
    let dir = brain.root().join("brain/Journal");
    for (snapshot, kind) in [
        (
            Snapshot {
                journal: "Unsafe\0".into(),
                ..Default::default()
            },
            "SecurityError",
        ),
        (
            Snapshot {
                journal: "x".repeat(2 * 1024 * 1024),
                ..Default::default()
            },
            "SecurityError",
        ),
        (
            Snapshot {
                meetings: vec![meeting("../escape")],
                ..Default::default()
            },
            "ValidationError",
        ),
        (
            Snapshot {
                meetings: vec![meeting("same"), meeting("same")],
                ..Default::default()
            },
            "ValidationError",
        ),
    ] {
        assert_eq!(
            nightly_sync(&brain, &[&Adapter(snapshot)], day)
                .unwrap_err()
                .kind,
            kind
        );
        assert!(!dir.exists());
    }
    std::os::unix::fs::symlink(brain.root(), &dir).unwrap();
    assert_eq!(
        nightly_sync(&brain, &[&FakeOpsAdapter], day)
            .unwrap_err()
            .kind,
        "SecurityError"
    );
    std::fs::remove_file(dir).unwrap();
    remember(&brain, "Independent page", "Preserve an unmanaged file.");
    let collision = brain.root().join("brain/pages/Current Work.md");
    let data = text(&brain, "pages/independent-page.md");
    fs::atomic_write(&collision, &data, 0o600).unwrap();
    assert!(nightly_sync(&brain, &[&FakeOpsAdapter], day).is_err());
    assert_eq!(fs::read_text(&collision).unwrap(), data);
}

#[test]
fn repair_policy_requires_tag_on_both_ends() {
    for policy in [RepairPolicy::Standalone, RepairPolicy::TagGated] {
        let (_temp, brain) = fixture();
        for (title, slug, tag, body) in [
            ("First Guide", "first-v2", true, "Synthetic procedure."),
            (
                "Second Guide",
                "second-v2",
                false,
                "Synthetic alternate procedure.",
            ),
            (
                "Unclassified",
                "unclassified",
                false,
                "Link [[first-guide]].",
            ),
            (
                "Classified",
                "classified",
                true,
                "Links [[first-guide]] and [[second-guide]].",
            ),
        ] {
            let tags = if tag {
                vec!["maintenance-safe".to_owned()]
            } else {
                vec![]
            };
            brain
                .remember(
                    title,
                    body,
                    CaptureOptions {
                        page_id: Some(slug),
                        tags: &tags,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let result = repair_easy(&brain, &[], policy).unwrap();
        let classified = text(&brain, "pages/classified.md");
        assert!(classified.contains("[[first-v2]]"));
        assert!(classified.contains(if policy == RepairPolicy::Standalone {
            "[[second-v2]]"
        } else {
            "[[second-guide]]"
        }));
        assert!(text(&brain, "pages/unclassified.md").contains(
            if policy == RepairPolicy::Standalone {
                "[[first-v2]]"
            } else {
                "[[first-guide]]"
            }
        ));
        if policy == RepairPolicy::TagGated {
            assert!(
                result["human_review"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"slug":"unclassified","reason":"unclassified-domain"}))
            );
        }
    }
}

fn proof(brain: &Brain, slug: &str, evidence: &str) -> VerifiedFact {
    VerifiedFact {
        slug: slug.into(),
        expected_sha256: fs::sha256(text(brain, &format!("pages/{slug}.md"))),
        old: "old".into(),
        new: "new".into(),
        evidence: evidence.into(),
    }
}

#[test]
fn repairs_preserve_sensitive_ambiguous_and_unverified_evidence() {
    let (_temp, brain) = fixture();
    for (title, slug, body) in [
        ("Filter Checklist", "filter-v2", "Synthetic procedure."),
        ("Common Title", "first-option", "First optional procedure."),
        (
            "Common Title",
            "second-option",
            "Second optional procedure.",
        ),
        (
            "Broken",
            "broken",
            "See [[filter-checklist]] and [[common-title]].",
        ),
        (
            "Duplicate A",
            "duplicate-a",
            "Identical synthetic procedure.",
        ),
        (
            "Duplicate B",
            "duplicate-b",
            "Identical synthetic procedure.",
        ),
        ("Equipment", "equipment", "- fact: equipment | state | old"),
        ("Other", "other", "- fact: equipment | state | manual"),
        ("Money", "money", "This costs old."),
        ("Machine", "machine", "old setting"),
        ("Repeated", "repeated", "old old"),
        ("Stale digest", "stale-digest", "old state"),
    ] {
        brain
            .remember(
                title,
                body,
                CaptureOptions {
                    page_id: Some(slug),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let mut stale = proof(&brain, "stale-digest", "Synthetic checklist");
    stale.expected_sha256 = "wrong".into();
    let verified = vec![
        proof(&brain, "equipment", "Synthetic checklist"),
        proof(&brain, "money", "Synthetic checklist"),
        proof(&brain, "machine", "tax evidence"),
        proof(&brain, "repeated", "Synthetic checklist"),
        stale,
    ];
    let before = run_dream(&brain, true).unwrap();
    assert!(
        before["contradictions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["subject"] == "equipment")
    );
    let result = repair_easy(&brain, &verified, RepairPolicy::Standalone).unwrap();
    assert!(text(&brain, "pages/broken.md").contains("[[filter-v2]] and [[common-title]]"));
    assert!(text(&brain, "pages/equipment.md").contains("| new"));
    assert!(text(&brain, "pages/duplicate-b.md").contains("status: pending_review"));
    for (slug, reason) in [
        ("money", "sensitive-domain"),
        ("machine", "sensitive-verification"),
    ] {
        assert!(
            result["human_review"]
                .as_array()
                .unwrap()
                .contains(&json!({"slug":slug,"reason":reason}))
        );
        assert!(text(&brain, &format!("pages/{slug}.md")).contains("old"));
    }
    assert!(text(&brain, "pages/repeated.md").contains("old old"));
    assert!(text(&brain, "pages/stale-digest.md").contains("old state"));
}

#[test]
fn nightly_report_retains_pre_repair_contradictions_and_dream_normalizes_duplicates() {
    let (_temp, brain) = fixture();
    remember(&brain, "Checklist", "- fact: unit | color | blue");
    remember(&brain, "Other checklist", "- fact: unit | color | green");
    remember(&brain, "Normalize A", "SYNTHETIC  DUPLICATE");
    remember(&brain, "Normalize B", "synthetic duplicate");
    let mut fact = proof(&brain, "checklist", "Synthetic checklist");
    fact.old = "blue".into();
    fact.new = "green".into();
    let adapter = Adapter(Snapshot {
        verified_facts: vec![fact],
        ..Default::default()
    });
    let result = run_nightly(&brain, &[&adapter], None, RepairPolicy::Standalone).unwrap();
    // The fixed UTC instant is the next calendar day in the filing timezone.
    assert_eq!(result["day"], "2026-11-15");
    assert!(
        result["dream"]["contradictions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let report = markdown::parse(&text(&brain, "reports/contradictions-2026-11-15.md")).unwrap();
    let report: Value = serde_json::from_str(&report.body).unwrap();
    assert_eq!(report["contradictions"][0]["evidence"][0]["object"], "blue");
    assert!(
        result["dream"]["duplicate_candidates"]
            .as_array()
            .unwrap()
            .len()
            >= 2
    );
    for name in ["normalize-a", "normalize-b"] {
        assert!(text(&brain, &format!("pages/{name}.md")).contains("status: active"));
    }
}

#[test]
fn metadata_chunks_use_python_line_boundaries_and_character_caps() {
    let body = format!("# Heading\r\n\r\n{}\u{2028}Later\n", "é".repeat(8192));
    let chunks = markdown::chunks(&body);
    assert_eq!(chunks[0].heading_line, 1);
    assert_eq!(chunks[0].start_line, 3);
    assert_eq!(chunks[0].body.chars().count(), 8192);
    assert_eq!(chunks[1].body, "\u{2028}");
    assert_eq!(chunks[2].start_line, 4);
    assert_eq!(markdown::chunks("")[0].body, "");
    assert_eq!(
        markdown::chunks("# Heading only\n")[0].heading,
        "Heading only"
    );
}

#[test]
fn audit_symlink_is_rejected_before_write() {
    let (_temp, brain) = fixture();
    let control = brain.root().join(".agent-brain");
    let target = control.join("state/audit-head.json");
    let outside = brain.root().join("untouched");
    fs::atomic_write(&outside, "untouched", 0o600).unwrap();
    std::fs::remove_file(&target).unwrap();
    std::os::unix::fs::symlink(&outside, &target).unwrap();
    assert_eq!(
        audit::append(
            &control,
            "2026-11-12T00:00:00Z",
            "test",
            "digest",
            json!({})
        )
        .unwrap_err()
        .kind,
        "SecurityError"
    );
    assert_eq!(fs::read_text(&outside).unwrap(), "untouched");
    assert!(!Path::new(&control.join("audit.jsonl")).exists());
}

#[test]
#[ignore = "requires the Python oracle; make verify runs this test explicitly"]
fn deterministic_python_sequence_matches_rust_operations_and_canonical_bytes() {
    use std::process::Command;
    let python = std::env::var("STAYDBRAIN_TEST_PYTHON")
        .expect("run make verify or set STAYDBRAIN_TEST_PYTHON");
    let project = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let oracle_tmp = tempfile::tempdir().unwrap();
    let output = Command::new(python)
        .arg(project.join("tests/native/oracle_sequence.py"))
        .arg(oracle_tmp.path())
        .current_dir(&project)
        .env("PYTHONPATH", project.join("src"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Python oracle exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();

    let (_temp, brain) = fixture();
    let mut result = vec![
        remember(
            &brain,
            "Café evidence",
            "An ordinary briefing phrase.\nSecond line.",
        ),
        remember(&brain, "Checklist", "An ordinary briefing checklist."),
    ];
    let items = brain.search("ordinary briefing", 10).unwrap();
    let citation = items[0]["citation"].clone();
    result.extend([
        json!(items),
        brain.brief("ordinary briefing", 5).unwrap(),
        brain.context_pack("ordinary briefing", 8192).unwrap(),
    ]);
    result.push(brain.verify_citation(&citation).unwrap());
    let path = brain.root().join(citation["path"].as_str().unwrap());
    fs::append_durable(&path, b"Extra line.\n").unwrap();
    result.extend([
        brain.verify_citation(&citation).unwrap(),
        brain.sync(false).unwrap(),
        brain.forget("checklist").unwrap(),
    ]);
    result.push(brain.delta("2000-01-01T00:00:00Z").unwrap());
    result.push(run_dream(&brain, true).unwrap());
    for _ in 0..2 {
        result.push(
            run_nightly(
                &brain,
                &[&FakeOpsAdapter],
                Some(date("2026-11-15")),
                RepairPolicy::Standalone,
            )
            .unwrap(),
        );
    }
    result.extend([brain.rebuild().unwrap(), brain.doctor()]);
    assert_eq!(result.len(), expected.len());
    for (step, (native, oracle)) in result.iter().zip(expected).enumerate() {
        assert_eq!(native, &oracle, "sequence step {step}");
    }
    let tree = |root: &Path| {
        walkdir::WalkDir::new(root)
            .into_iter()
            .map(std::result::Result::unwrap)
            .filter(|d| d.file_type().is_file())
            .filter_map(|d| {
                let rel = d.path().strip_prefix(root).unwrap();
                let name = rel.to_str().unwrap();
                if name.starts_with("brain/")
                    || name.starts_with(".obsidian/")
                    || name == "AGENT-BRAIN.md"
                    || matches!(
                        name,
                        ".gitignore" | ".agent-brain/audit.jsonl" | ".agent-brain/config.toml"
                    )
                    || name.starts_with(".agent-brain/state/")
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = d.metadata().unwrap().permissions().mode() & 0o777;
                    Some((
                        rel.to_owned(),
                        (mode, fs::sha256(fs::read(d.path()).unwrap())),
                    ))
                } else {
                    None
                }
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(tree(brain.root()), tree(oracle_tmp.path()));
    let oracle_root = oracle_tmp.path().canonicalize().unwrap();
    for name in [
        ".agent-brain/index.sqlite3",
        ".agent-brain/backups/index-2026-11-16.sqlite3",
    ] {
        let snapshots: Vec<_> = [brain.root(), &oracle_root]
            .iter()
            .map(|root| {
                let conn = db::connect(&root.join(name), false).unwrap();
                let mut snapshots = Vec::new();
                for table in [
                    "pages",
                    "pages_fts",
                    "chunks",
                    "chunks_fts",
                    "vocabulary",
                    "links",
                    "facts",
                    "audit",
                    "runs",
                    "source_checkpoints",
                ] {
                    let mut all = conn
                        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                        .unwrap();
                    let columns = all.column_count();
                    let rows = all
                        .query_map([], |row| {
                            (0..columns)
                                .map(|column| row.get::<_, rusqlite::types::Value>(column))
                                .collect::<rusqlite::Result<Vec<_>>>()
                        })
                        .unwrap()
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .unwrap();
                    snapshots.push(rows);
                }
                snapshots
            })
            .collect();
        assert_eq!(snapshots[0], snapshots[1], "logical rows in {name}");
    }
}

#[test]
fn rebuild_waits_for_a_sqlite_reader_transaction() {
    let (_dir, brain) = fixture();
    let note = remember(&brain, "Reader fixture", "Old generation evidence.");
    let path = brain.root().join(".agent-brain/index.sqlite3");
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    let read = || {
        reader
            .query_row(
                "SELECT body FROM pages WHERE slug='reader-fixture'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    assert!(read().contains("Old generation"));
    let note = brain
        .root()
        .join("brain")
        .join(note["path"].as_str().unwrap());
    fs::atomic_write(
        &note,
        fs::read_text(&note)
            .unwrap()
            .replace("Old generation", "New generation"),
        0o600,
    )
    .unwrap();

    let (send, receive) = std::sync::mpsc::channel();
    let cloned = brain.clone();
    let worker = std::thread::spawn(move || send.send(cloned.rebuild()).unwrap());
    assert!(matches!(
        receive.recv_timeout(std::time::Duration::from_millis(150)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(read().contains("Old generation"));
    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);
    assert!(
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .is_ok()
    );
    worker.join().unwrap();
    assert!(
        brain.entity("reader-fixture").unwrap()["body"]
            .as_str()
            .unwrap()
            .contains("New generation")
    );
}

#[cfg(target_os = "linux")] // APFS rejects an on-disk non-UTF-8 name.
#[test]
fn non_utf8_vault_rebuild_leaves_replacement_character_sibling_alone() {
    use std::os::unix::ffi::OsStringExt;
    let parent = tempfile::tempdir().unwrap();
    let odd = parent
        .path()
        .join(std::ffi::OsString::from_vec(b"vault-\xff".to_vec()));
    let sibling = parent.path().join("vault-�");
    let brain = Brain::init(&odd).unwrap();
    remember(&brain, "First fixture", "Old canonical text.");
    let other = Brain::init(&sibling).unwrap();
    let db = other.root().join(".agent-brain/index.sqlite3");
    std::fs::write(db.with_file_name("index.sqlite3-wal"), b"sibling wal").unwrap();
    std::fs::write(
        db.with_file_name("index.sqlite3.new-shm"),
        b"sibling staging",
    )
    .unwrap();
    brain.rebuild().unwrap();
    assert_eq!(
        std::fs::read(db.with_file_name("index.sqlite3-wal")).unwrap(),
        b"sibling wal"
    );
    assert_eq!(
        std::fs::read(db.with_file_name("index.sqlite3.new-shm")).unwrap(),
        b"sibling staging"
    );
    assert_eq!(
        brain.entity("first-fixture").unwrap()["title"],
        "First fixture"
    );
}

#[test]
fn oversized_ingest_and_sync_quarantine_full_stream_digest() {
    let (_dir, brain) = fixture();
    let source = brain.root().join("source");
    std::fs::create_dir(&source).unwrap();
    let toml = format!(
        "max_ingest_bytes = 4096\nallowlisted_roots = [{}]\n",
        json!(source)
    );
    let control = brain.root().join(".agent-brain");
    fs::atomic_write(&control.join("config.toml"), toml, 0o600).unwrap();
    brain
        .register_source("fixture", &source, "tracked")
        .unwrap();
    let path = source.join("oversized.md");
    let bytes = format!(
        "{}Tail beyond the first read.\n",
        "synthetic text\n".repeat(10_000)
    );
    let digest = fs::sha256(&bytes);
    fs::atomic_write(&path, &bytes, 0o600).unwrap();
    assert_eq!(
        brain.ingest("fixture", "oversized.md").unwrap_err().reasons,
        ["max_bytes_exceeded"]
    );
    assert!(
        !brain
            .root()
            .join("brain/sources/fixture/oversized.md")
            .exists()
    );
    let canonical = brain.root().join("brain/pages/oversized.md");
    fs::atomic_write(&canonical, &bytes, 0o600).unwrap();
    assert_eq!(
        brain.sync(false).unwrap_err().reasons,
        ["max_bytes_exceeded"]
    );
    assert_eq!(fs::sha256(std::fs::read(&canonical).unwrap()), digest);
    assert_eq!(
        brain.quarantine_list().unwrap(),
        json!([{"sha256":digest,"reasons":["max_bytes_exceeded"]}])
    );
}

#[test]
fn source_allowlist_normalizes_dotdot_without_hiding_symlinks() {
    let (_dir, brain) = fixture();
    let root = brain.root().join("imports");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(root.join("dir/inside")).unwrap();
    std::os::unix::fs::symlink(root.join("dir"), root.join("alias")).unwrap();
    let config = brain.root().join(".agent-brain/config.toml");
    let allow = |relative| {
        fs::atomic_write(
            &config,
            format!("allowlisted_roots = [{}]\n", json!(root.join(relative))),
            0o600,
        )
        .unwrap()
    };
    allow("sub/../dir");
    assert_eq!(
        brain.config().unwrap().allowlisted_roots,
        [root.join("dir")]
    );
    assert!(
        brain
            .register_source("safe", &root.join("sub/../dir/inside"), "tracked")
            .is_ok()
    );
    assert_eq!(
        brain
            .register_source("unsafe", &root.join("alias/../dir/inside"), "tracked")
            .unwrap_err()
            .reasons,
        ["symlink"]
    );
    allow("alias/../dir");
    assert_eq!(brain.config().unwrap_err().reasons, ["symlink"]);
}

#[test]
fn rust_dream_contenders_serialize_stale_pid_takeover() {
    let (_dir, brain) = fixture();
    let path = brain.root().join(".agent-brain/dream.lock");
    std::fs::write(&path, "2147483647").unwrap();
    let enter = Arc::new(std::sync::Barrier::new(9));
    let release = Arc::new(std::sync::Barrier::new(9));
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (enter, release, path) = (&enter, &release, &path);
                scope.spawn(move || {
                    enter.wait();
                    let result = staydbrain_core::dream::DreamLock::acquire(path);
                    release.wait();
                    result.is_ok()
                })
            })
            .collect();
        enter.wait();
        release.wait();
        assert_eq!(
            handles
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(|won| *won)
                .count(),
            1
        );
    });
    assert!(!path.exists());
}

#[test]
fn audit_crash_after_append_still_fails_closed() {
    let (_dir, brain) = fixture();
    remember(&brain, "Audit fixture", "Memory evidence.");
    let control = brain.root().join(".agent-brain");
    let head = control.join("state/audit-head.json");
    let original_head = fs::read(&head).unwrap();
    let appended = audit::append(
        &control,
        "2026-11-16T00:30:00Z",
        "test",
        "digest",
        json!({}),
    )
    .unwrap();
    // Recreate the original crash window: log on disk, previous durable head.
    fs::atomic_write(&head, &original_head, 0o600).unwrap();
    let log = fs::read(&control.join("audit.jsonl")).unwrap();
    let err = audit::verify(&control).unwrap_err();
    assert_eq!(err.message, "audit truncation or head tampering detected");
    assert!(
        audit::append(
            &control,
            "2026-11-16T00:30:00Z",
            "test",
            "digest",
            json!({})
        )
        .is_err()
    );
    assert_eq!(fs::read(&control.join("audit.jsonl")).unwrap(), log);
    assert_eq!(fs::read(&head).unwrap(), original_head);
    assert_eq!(appended["seq"], 2);
}

#[test]
fn shared_front_matter_accepts_hour_only_timestamps() {
    let fixture = include_str!("../../../tests/fixtures/reduced-iso-time.md");
    let parsed = markdown::parse(fixture).unwrap();
    let expected: Timestamp = "2026-12-03T04:00:00Z".parse().unwrap();
    for field in ["created", "updated"] {
        assert_eq!(markdown::timestamp(parsed.field(field)), Some(expected));
    }
}

#[test]
fn rebuild_and_dream_discard_corrupt_or_orphaned_index_sidecars() {
    for (missing, dream) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_dir, brain) = fixture();
        remember(&brain, "Recovery fixture", "Preserved canonical evidence.");
        let index = brain.root().join(".agent-brain/index.sqlite3");
        if missing {
            std::fs::remove_file(&index).unwrap();
        } else {
            std::fs::write(&index, b"not a SQLite database").unwrap();
        }
        let sidecars = [
            "index.sqlite3-wal",
            "index.sqlite3-shm",
            "index.sqlite3-journal",
        ];
        for name in sidecars {
            std::fs::write(index.with_file_name(name), b"disposable damaged sidecar").unwrap();
        }
        if dream {
            assert_eq!(run_dream(&brain, false).unwrap()["integrity"], "ok");
            assert!(
                brain
                    .root()
                    .join(".agent-brain/backups/index-2026-11-16.sqlite3")
                    .is_file()
            );
        } else {
            assert_eq!(brain.rebuild().unwrap()["indexed"], 2);
        }
        assert_eq!(
            brain.entity("recovery-fixture").unwrap()["body"],
            "Preserved canonical evidence.\n"
        );
        assert_eq!(brain.doctor()["ok"], true);
        for name in sidecars {
            let path = index.with_file_name(name);
            if path.exists() {
                assert_ne!(std::fs::read(path).unwrap(), b"disposable damaged sidecar");
            }
        }
    }
}

#[test]
fn source_symlink_with_trailing_separator_is_rejected() {
    let (_dir, brain) = fixture();
    let actual = brain.root().join("actual");
    std::fs::create_dir(&actual).unwrap();
    let alias = brain.root().join("linked");
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    let mut trailing = alias.into_os_string();
    trailing.push("///");
    let trailing = std::path::PathBuf::from(trailing);
    let config = brain.root().join(".agent-brain/config.toml");
    fs::atomic_write(
        &config,
        format!("allowlisted_roots = [{}]\n", json!(actual)),
        0o600,
    )
    .unwrap();
    assert_eq!(
        brain
            .register_source("test", &trailing, "tracked")
            .unwrap_err()
            .reasons,
        ["symlink"]
    );
    fs::atomic_write(
        &config,
        format!("allowlisted_roots = [{}]\n", json!(trailing)),
        0o600,
    )
    .unwrap();
    assert_eq!(brain.config().unwrap_err().reasons, ["symlink"]);
}

#[test]
fn timestamps_reject_bracketed_timezone_annotations() {
    for stamp in [
        "2026-12-03T04:00:00Z[America/New_York]",
        "2026-12-03T04:00:00-05:00[America/New_York]",
        "2026-12-03T04:00[!UTC]",
        "2026-12-03T04:00[UTC]",
    ] {
        assert!(markdown::timestamp(stamp).is_none(), "{stamp}");
    }
}
