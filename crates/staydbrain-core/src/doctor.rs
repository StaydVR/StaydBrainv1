use crate::{
    Brain, Result, audit,
    brain::{Parsed, chunk_id},
    evidence::rows,
    markdown, obsidian,
};
use serde_json::{Value, json};

impl Brain {
    pub fn doctor(&self) -> Value {
        if !self.brain_dir.is_dir() || !self.control.is_dir() {
            return json!({"ok":false,"issues":["uninitialized_repository"],"checks":{}});
        }
        let (mut issues, mut checks) = obsidian::doctor(&self.root);
        if self
            .config()
            .and_then(|_| crate::config::load_sources(&self.root))
            .is_ok()
        {
            checks["config"] = json!("ok");
        } else {
            issues.push("config_or_source_registry_invalid");
            checks["config"] = json!("failed");
        }
        let parsed = match self
            .require()
            .and_then(|_| self.clone().read_only().parsed())
        {
            Ok(parsed) => {
                checks["canonical_documents"] = json!(parsed.len());
                parsed
            }
            Err(_) => {
                issues.push("canonical_documents_invalid");
                checks["canonical_documents"] = json!("failed");
                Vec::new()
            }
        };
        match self.require().and_then(|_| audit::verify(&self.control)) {
            Ok(audit) => checks["audit_chain"] = json!(audit["entries"].as_array().unwrap().len()),
            Err(error) if error.kind == audit::LOCK_ERROR => {
                issues.push("audit_lock_unavailable");
                checks["audit_chain"] = json!("unavailable");
            }
            Err(_) => {
                issues.push("audit_chain_invalid");
                checks["audit_chain"] = json!("failed");
            }
        }
        match self.inspect_index(&parsed, &mut checks) {
            Ok(true) => {}
            Ok(false) => issues.push("database_invalid_or_stale"),
            Err(_) => {
                issues.push("database_corrupted_or_missing");
                checks["database"] = json!("failed");
            }
        }
        json!({"ok":issues.is_empty(),"issues":issues,"checks":checks})
    }

    fn inspect_index(&self, parsed: &[Parsed], checks: &mut Value) -> Result<bool> {
        let conn = self.clone().read_only().database(false)?;
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        let ids = rows(
            &conn,
            "SELECT id,content_hash FROM pages WHERE deleted=0 ORDER BY id",
            [],
        )?;
        let page_fts = rows(&conn, "SELECT page_id FROM pages_fts ORDER BY page_id", [])?;
        let chunks = rows(
            &conn,
            "SELECT id,page_id,heading,heading_line,start_line,end_line,body FROM chunks ORDER BY id",
            [],
        )?;
        let chunk_fts = rows(
            &conn,
            "SELECT chunk_id FROM chunks_fts ORDER BY chunk_id",
            [],
        )?;
        let vocabulary = rows(
            &conn,
            "SELECT term,document_frequency FROM vocabulary ORDER BY term",
            [],
        )?;
        let mut active: Vec<_> = parsed.iter().filter(|p| p.doc.active()).collect();
        active.sort_by_key(|p| p.doc.field("id"));
        let expected_ids: Vec<_> = active
            .iter()
            .map(|p| json!({"id":p.doc.field("id"),"content_hash":p.digest}))
            .collect();
        let expected_fts: Vec<_> = active
            .iter()
            .filter(|p| p.eligible(&self.root))
            .map(|p| json!({"page_id":p.doc.field("id")}))
            .collect();
        let mut expected_chunks = Vec::new();
        for p in active.into_iter().filter(|p| p.eligible(&self.root)) {
            let id = p.doc.field("id");
            for (ordinal, c) in markdown::chunks(&p.doc.body).iter().enumerate() {
                expected_chunks.push(json!({"id":chunk_id(id,ordinal,c),"page_id":id,"heading":c.heading,
                    "heading_line":c.heading_line,"start_line":c.start_line,"end_line":c.end_line,"body":c.body}));
            }
        }
        expected_chunks.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let expected_chunk_fts: Vec<_> = expected_chunks
            .iter()
            .map(|c| json!({"chunk_id":c["id"]}))
            .collect();
        let expected_vocab: Vec<_> = self
            .vocabulary(parsed)
            .into_iter()
            .map(|(term, freq)| json!({"term":term,"document_frequency":freq}))
            .collect();
        checks["database"] = json!(integrity);
        checks["indexed_chunks"] = json!(chunks.len());
        checks["indexed_chunk_fts"] = json!(chunk_fts.len());
        checks["indexed_vocabulary"] = json!(vocabulary.len());
        Ok(integrity == "ok"
            && ids == expected_ids
            && page_fts == expected_fts
            && chunks == expected_chunks
            && chunk_fts == expected_chunk_fts
            && vocabulary == expected_vocab)
    }
}
