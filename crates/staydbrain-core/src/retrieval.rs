use crate::{Result, markdown, wire::round6};
use regex::Regex;
use rusqlite::{Connection, Row, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
};

pub(crate) const BODY_BUDGET: usize = 16 * 1024 * 1024;
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+(?:['’][\p{L}\p{N}]+)?").unwrap());
static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\x1c-\x1f]+").unwrap());
const STOP: [&str; 27] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "how", "in", "is", "it", "of",
    "on", "or", "that", "the", "to", "what", "when", "where", "which", "who", "why", "with",
];
const FIELDS: [&str; 4] = ["body", "heading", "title", "slug"];

fn token(value: &str) -> String {
    markdown::fold(value)
        .replace('’', "'")
        .chars()
        .take(64)
        .collect()
}
fn normalized(text: &str) -> String {
    TOKEN
        .find_iter(text)
        .map(|m| token(m.as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}
pub(crate) fn compact(text: &str) -> String {
    WS.replace_all(text, " ").trim().to_owned()
}

pub fn terms(text: &str, maximum: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    TOKEN
        .find_iter(text)
        .map(|m| token(m.as_str()))
        .filter(|term| seen.insert(term.clone()))
        .take(maximum)
        .collect()
}

pub(crate) fn vocabulary(values: impl IntoIterator<Item = String>) -> BTreeMap<String, i64> {
    let mut frequencies = BTreeMap::new();
    for value in values {
        for term in terms(&value, 50_000) {
            if frequencies.len() < 50_000 || frequencies.contains_key(&term) {
                *frequencies.entry(term).or_default() += 1;
            }
        }
    }
    frequencies
}

fn distance(left: &str, right: &str, maximum: usize) -> usize {
    let left: Vec<_> = left.chars().collect();
    let right: Vec<_> = right.chars().collect();
    if left.len().abs_diff(right.len()) > maximum {
        return maximum + 1;
    }
    let mut older = Vec::new();
    let mut prev: Vec<_> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut current = vec![i + 1];
        let mut minimum = i + 1;
        for (j, b) in right.iter().enumerate() {
            let mut value = (current[j] + 1)
                .min(prev[j + 1] + 1)
                .min(prev[j] + usize::from(a != b));
            if i > 0 && j > 0 && *a == right[j - 1] && left[i - 1] == *b {
                value = value.min(older[j - 1] + 1);
            }
            minimum = minimum.min(value);
            current.push(value);
        }
        if minimum > maximum {
            return maximum + 1;
        }
        older = std::mem::replace(&mut prev, current);
    }
    prev[right.len()]
}

fn literal(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

// Python isdigit accepts Decimal and Digit, but excludes other Numeric characters.
static DIGITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"^[\p{Nd}\u{b2}-\u{b3}\u{b9}\u{1369}-\u{1371}\u{19da}\u{2070}\u{2074}-\u{2079}",
    r"\u{2080}-\u{2089}\u{2460}-\u{2468}\u{2474}-\u{247c}\u{2488}-\u{2490}\u{24ea}\u{24f5}-\u{24fd}",
    r"\u{24ff}\u{2776}-\u{277e}\u{2780}-\u{2788}\u{278a}-\u{2792}\u{10a40}-\u{10a43}",
    r"\u{10e60}-\u{10e68}\u{11052}-\u{1105a}\u{1f100}-\u{1f10a}]+$"
)).unwrap()
});

pub(crate) fn analyze(conn: &Connection, query: &str) -> Result<(Vec<String>, Value)> {
    let original = terms(query, 32);
    let meaningful: Vec<_> = original
        .iter()
        .filter(|v| !STOP.contains(&v.as_str()))
        .cloned()
        .collect();
    let mut strategy = if meaningful.is_empty() && !original.is_empty() {
        "stopwords_retained"
    } else if meaningful.len() != original.len() {
        "stopwords_removed"
    } else {
        "staged"
    };
    let base = if meaningful.is_empty() {
        &original
    } else {
        &meaningful
    };
    let (mut comparisons, mut cells, mut exhausted) = (0, 0, false);
    let mut corrections = BTreeMap::new();
    let mut lookup =
        conn.prepare("SELECT EXISTS(SELECT 1 FROM chunks_fts WHERE chunks_fts MATCH ?)")?;
    let mut vocab = conn.prepare("SELECT term,document_frequency FROM vocabulary WHERE substr(term,1,1)=? AND length(term) BETWEEN ? AND ? ORDER BY document_frequency DESC,term LIMIT 256")?;
    for value in base {
        let len = value.chars().count();
        if len < 4
            || ["and", "match", "near", "not", "or"].contains(&value.as_str())
            || DIGITS.is_match(value)
            || lookup.query_row([literal(value)], |r| r.get::<_, bool>(0))?
        {
            continue;
        }
        let maximum = if len < 6 { 1 } else { 2 };
        let first = value.chars().next().unwrap();
        let candidates = vocab.query_map(
            params![first.to_string(), len - maximum, len + maximum],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        let mut best = None;
        for row in candidates {
            let (candidate, frequency) = row?;
            let clen = candidate.chars().count();
            if comparisons >= 4096 || cells + len * clen > 1_000_000 {
                exhausted = true;
                break;
            }
            comparisons += 1;
            cells += len * clen;
            let d = distance(value, &candidate, maximum);
            if d <= maximum && 1.0 - d as f64 / len.max(clen) as f64 >= 0.72 {
                let candidate = (d, -frequency, candidate);
                if best.as_ref().is_none_or(|b| candidate < *b) {
                    best = Some(candidate);
                }
            }
        }
        if let Some((_, _, candidate)) = best {
            corrections.insert(value.clone(), candidate);
        }
    }
    if !corrections.is_empty() {
        strategy = "typo_recovery";
    }
    let effective: Vec<_> = base
        .iter()
        .map(|value| corrections.get(value).unwrap_or(value).clone())
        .collect();
    let expanded: Vec<_> = base.iter().filter_map(|v| corrections.get(v)).collect();
    let analysis = json!({"original_terms":original,"effective_terms":effective,"expanded_terms":expanded,
        "corrected_terms":corrections,"correction_comparisons":comparisons,"correction_cells":cells,
        "correction_budget_exhausted":exhausted,"strategy":strategy});
    Ok((effective, analysis))
}

pub(crate) fn marks(size: usize) -> String {
    std::iter::repeat_n("?", size).collect::<Vec<_>>().join(",")
}

fn hits(conn: &Connection, expression: &str, rowids: &[i64]) -> Result<HashSet<i64>> {
    let mut found = HashSet::new();
    for batch in rowids.chunks(400) {
        let sql = format!(
            "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ? AND rowid IN ({})",
            marks(batch.len())
        );
        let bound = std::iter::once(Sql::Text(expression.to_owned()))
            .chain(batch.iter().map(|&id| Sql::Integer(id)));
        let mut statement = conn.prepare_cached(&sql)?;
        for row in statement.query_map(params_from_iter(bound), |r| r.get(0))? {
            found.insert(row?);
        }
    }
    Ok(found)
}

#[derive(Debug)]
pub(crate) struct Candidate {
    pub rowid: i64,
    pub chunk_id: String,
    pub heading: String,
    pub heading_line: usize,
    pub start: usize,
    pub end: usize,
    pub chunk: String,
    pub id: String,
    pub slug: String,
    pub title: String,
    pub kind: String,
    pub path: String,
    pub hash: String,
    pub updated: String,
    pub tier: String,
    bm25: f64,
    ranks: Vec<(&'static str, f64, usize)>,
}

impl Candidate {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            rowid: row.get(0)?,
            chunk_id: row.get(1)?,
            heading: row.get(2)?,
            heading_line: row.get(3)?,
            start: row.get(4)?,
            end: row.get(5)?,
            chunk: row.get(6)?,
            id: row.get(7)?,
            slug: row.get(8)?,
            title: row.get(9)?,
            kind: row.get(10)?,
            path: row.get(11)?,
            hash: row.get(12)?,
            updated: row.get(13)?,
            tier: row.get(14)?,
            bm25: row.get(15)?,
            ranks: Vec::new(),
        })
    }
}

pub(crate) struct Ranked {
    pub row: Candidate,
    pub score: f64,
    pub ranking: Value,
    pub stages: Vec<&'static str>,
    pub matched: Vec<String>,
    pub evidence_source: &'static str,
    pub coverage: f64,
    pub match_type: &'static str,
    pub snippet: String,
}

fn bm25_signal(score: f64) -> f64 {
    let magnitude = score.abs();
    magnitude / (1.0 + magnitude)
}

fn snippet(body: &str, effective: &[String]) -> String {
    let body = compact(body);
    let folded = markdown::fold(&body);
    let center = effective
        .iter()
        .filter_map(|t| folded.find(t).map(|i| folded[..i].chars().count()))
        .min()
        .unwrap_or(0);
    let chars: Vec<_> = body.chars().collect();
    let mut start = center.saturating_sub(260 / 3);
    let end = chars.len().min(start + 260);
    if start != 0 {
        start = chars
            .iter()
            .enumerate()
            .skip(start)
            .find(|(_, c)| **c == ' ')
            .map_or(0, |(i, _)| i + 1);
    }
    let text: String = chars.get(start..end).unwrap_or_default().iter().collect();
    format!(
        "{}{}{}",
        if start != 0 { "… " } else { "" },
        text.trim(),
        if end < chars.len() { " …" } else { "" }
    )
}

const STAGE_SQL: &str = "WITH diverse AS (SELECT chunk_id FROM (
    SELECT c.id chunk_id,row_number() OVER (PARTITION BY p.id ORDER BY c.start_line,c.id) page_rank
    FROM chunks_fts JOIN chunks c ON c.id=chunks_fts.chunk_id JOIN pages p ON p.id=c.page_id
    WHERE chunks_fts MATCH ? AND p.deleted=0) WHERE page_rank<=?)
    SELECT chunks_fts.rowid,c.id,c.heading,c.heading_line,c.start_line,c.end_line,c.body,p.id,p.slug,p.title,p.type,p.path,
    p.content_hash,p.updated,p.storage_tier,bm25(chunks_fts) bm25_score FROM chunks_fts
    JOIN diverse d ON d.chunk_id=chunks_fts.chunk_id JOIN chunks c ON c.id=chunks_fts.chunk_id
    JOIN pages p ON p.id=c.page_id WHERE chunks_fts MATCH ? ORDER BY bm25_score,c.id LIMIT ?";

pub(crate) fn retrieve(
    conn: &Connection,
    effective: &[String],
    limit: usize,
) -> Result<Vec<Ranked>> {
    let literals: Vec<_> = effective.iter().map(|v| literal(v)).collect();
    let phrase = effective.join(" ");
    let multi = effective.len() > 1;
    let mut stages = Vec::new();
    if multi {
        stages.push(("phrase", 0.55, literal(&phrase)));
    }
    stages.push(("all_terms", 0.35, literals.join(" AND ")));
    if multi {
        stages.push(("any_terms", 0.20, literals.join(" OR ")));
    }

    let mut candidates = HashMap::new();
    let mut stmt = conn.prepare(STAGE_SQL)?;
    for (stage, weight, expression) in stages {
        let rows = stmt.query_map(
            params![expression, 4, expression, (limit * 10).clamp(50, 250)],
            Candidate::read,
        )?;
        for (i, row) in rows.enumerate() {
            let row = row?;
            candidates
                .entry(row.rowid)
                .or_insert(row)
                .ranks
                .push((stage, weight, i + 1));
        }
    }
    let ids: Vec<_> = candidates.keys().copied().collect();
    let matches = literals
        .iter()
        .map(|term| hits(conn, term, &ids))
        .collect::<Result<Vec<_>>>()?;
    let coverage = |v: &str| {
        let terms: HashSet<_> = terms(v, 2048).into_iter().collect();
        effective
            .iter()
            .filter(|term| terms.contains(*term))
            .count() as f64
            / effective.len() as f64
    };
    let mut ranked: Vec<_> = candidates.into_values().map(|row| {
        let coverage_all = matches.iter().filter(|hits| hits.contains(&row.rowid)).count() as f64 / effective.len() as f64;
        let slug = row.slug.replace('-', " ");
        let exact = multi && [&row.title,&row.heading,&slug,&row.chunk].iter().any(|v| normalized(v).contains(&phrase));
        let fusion = row.ranks.iter().map(|(_,w,n)| w/(5+n) as f64).sum::<f64>();
        let (title,heading,slug) = (coverage(&row.title),coverage(&row.heading),coverage(&slug));
        let bm25 = bm25_signal(row.bm25);
        let score = 10.0*fusion + 4.0*coverage_all + if exact { 2.5 } else { 0.0 }
            + 1.4*title + 1.6*heading + 0.7*slug + 0.1*bm25;
        let ranking = json!({"rank_fusion":round6(fusion),"bm25_signal":round6(bm25),"exact_phrase":exact,
            "title_boost":round6(title),"heading_boost":round6(heading),"slug_boost":round6(slug)});
        let stages = row.ranks.iter().map(|(stage,_,_)| *stage).collect();
        Ranked { row,score,ranking,stages,matched:Vec::new(),evidence_source:"",coverage:0.0,match_type:"",snippet:String::new() }
    }).collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.row.id.cmp(&b.row.id))
            .then_with(|| a.row.start.cmp(&b.row.start))
            .then_with(|| a.row.chunk_id.cmp(&b.row.chunk_id))
    });
    let one_page = ranked
        .first()
        .zip(ranked.last())
        .is_some_and(|(a, _)| ranked.iter().all(|r| r.row.id == a.row.id));
    let mut counts = HashMap::new();
    let mut selected = Vec::new();
    let mut deferred = Vec::new();
    for item in ranked {
        let count = counts.entry(item.row.id.clone()).or_insert(0);
        if *count < 2 {
            *count += 1;
            selected.push(item);
        } else if one_page {
            deferred.push(item);
        }
        if selected.len() == limit {
            break;
        }
    }
    if one_page {
        selected.extend(deferred.into_iter().take(limit - selected.len()));
    }
    let selected_ids: Vec<_> = selected.iter().map(|item| item.row.rowid).collect();
    let mut field_hits = Vec::new();
    for field in FIELDS {
        field_hits.push(
            literals
                .iter()
                .map(|t| hits(conn, &format!("{field} : ({t})"), &selected_ids))
                .collect::<Result<Vec<_>>>()?,
        );
    }
    for item in &mut selected {
        for (field, matches) in FIELDS.into_iter().zip(&field_hits) {
            let matched: Vec<_> = effective
                .iter()
                .zip(matches)
                .filter(|(_, m)| m.contains(&item.row.rowid))
                .map(|(t, _)| t.clone())
                .collect();
            if item.evidence_source.is_empty() || item.matched.len() < matched.len() {
                item.matched = matched;
                item.evidence_source = field;
            }
        }
        let row = &item.row;
        let field_text = match item.evidence_source {
            "body" => &row.chunk,
            "heading" => &row.heading,
            "title" => &row.title,
            _ => &row.slug,
        };
        let exact_value = if item.evidence_source == "slug" {
            field_text.replace('-', " ")
        } else {
            field_text.clone()
        };
        item.coverage = item.matched.len() as f64 / effective.len() as f64;
        item.match_type = if multi && normalized(&exact_value).contains(&phrase) {
            "exact_phrase"
        } else if item.coverage == 1.0 {
            "all_terms"
        } else {
            "partial"
        };
        item.snippet = if item.evidence_source == "body" {
            snippet(field_text, effective)
        } else {
            field_text.clone()
        };
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typo_recovery_excludes_only_python_digit_tokens() {
        assert!(DIGITS.is_match("١٢٣٤"));
        assert!(DIGITS.is_match("²²²²"));
        assert!(!DIGITS.is_match("ⅳⅳⅳⅳ"));
        assert!(!DIGITS.is_match("⅕⅖⅗⅘"));
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE chunks_fts USING fts5(body);
            CREATE TABLE vocabulary(term TEXT,document_frequency INTEGER);
            INSERT INTO vocabulary VALUES('ⅳⅳⅳⅴ',1),('²²²³',1);",
        )
        .unwrap();
        let (_, roman) = analyze(&conn, "ⅣⅣⅣⅣ").unwrap();
        let (_, digits) = analyze(&conn, "²²²²").unwrap();
        assert_eq!(roman["corrected_terms"], json!({"ⅳⅳⅳⅳ":"ⅳⅳⅳⅴ"}));
        assert_eq!(digits["corrected_terms"], json!({}));
    }

    #[test]
    fn bm25_signal_is_higher_for_stronger_negative_scores() {
        assert!(bm25_signal(-4.0) > bm25_signal(-0.1));
        assert_eq!(bm25_signal(0.0), 0.0);
    }

    #[test]
    fn candidate_coverage_is_not_truncated_at_one_thousand_chunks() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE VIRTUAL TABLE chunks_fts USING fts5(body);")
            .unwrap();
        let mut insert = conn
            .prepare("INSERT INTO chunks_fts(rowid,body) VALUES(?,'shared sentinel')")
            .unwrap();
        let ids: Vec<_> = (1..=1105).collect();
        for &id in &ids {
            insert.execute([id]).unwrap();
        }
        assert_eq!(
            hits(&conn, "sentinel", &ids).unwrap(),
            ids.into_iter().collect()
        );
    }

    #[test]
    fn unicode_terms_fold_without_fts_operators() {
        assert_eq!(
            terms("Straße STRASSE l’arbre l'arbre e\u{301} Ⅳ ١٢ _", 32),
            ["strasse", "l'arbre", "e", "ⅳ", "١٢"]
        );
    }
}
