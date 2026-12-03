use crate::{Error, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use unicode_casefold::UnicodeCaseFold;

const FIELDS: [&str; 9] = [
    "id", "slug", "title", "type", "created", "updated", "tags", "source", "status",
];
const MAX_CHUNK_CHARS: usize = 8192;

macro_rules! pattern {
    ($name:ident, $value:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($value).unwrap());
    };
}
pattern!(
    ID,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
);
pattern!(SLUG, r"^[a-z0-9][a-z0-9._-]{0,127}$");
pattern!(LEGACY_LINK, r"^([a-z][a-z0-9_-]*):([a-z0-9][a-z0-9._/-]*)$");
pattern!(
    FACT,
    r"(?im)^\s*-\s*fact:\s*([^|\n]+)\|([^|\n]+)\|([^|\n]+)\s*$"
);
pattern!(HEADING, r"^#{1,6}[ \t]+(.+?)\s*#*\s*$");
pattern!(HEADING_START, r"^#{1,6}[ \t]+");
pattern!(
    LINE_BREAK,
    r"\r\n|[\n\r\x0b\x0c\x1c-\x1e\u{85}\u{2028}\u{2029}]"
);
pattern!(NON_SLUG, r"[^a-z0-9]+");

pub(crate) static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\[\[(?P<destination>[a-z0-9][a-z0-9._/:-]*)(?:\|[^\]\n]+)?\]\]",
        r"(?:[ \t]*<!--[ \t]*agent-brain:relationship=(?P<relationship>[a-z][a-z0-9_-]*)[ \t]*-->)?"
    ))
    .unwrap()
});

pub type Metadata = Map<String, Value>;

#[derive(Debug, Clone)]
pub struct Document {
    pub meta: Metadata,
    pub body: String,
}

impl Document {
    pub fn field(&self, key: &str) -> &str {
        self.meta.get(key).and_then(Value::as_str).unwrap_or("")
    }
    pub fn active(&self) -> bool {
        self.meta
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active")
            == "active"
    }
}

#[derive(Debug)]
pub struct Chunk<'a> {
    pub heading: &'a str,
    pub heading_line: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub body: &'a str,
}

pub(crate) fn fold(text: &str) -> String {
    text.case_fold().collect()
}

pub fn slug(text: &str) -> Result<String> {
    let lower = text.to_lowercase();
    let slug: String = NON_SLUG
        .replace_all(&lower, "-")
        .trim_matches('-')
        .chars()
        .take(80)
        .collect();
    if slug.is_empty() {
        return Err(Error::validation("title cannot produce a safe slug"));
    }
    Ok(slug)
}

pub(crate) fn lines(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut cursor = 0;
    for found in LINE_BREAK.find_iter(text) {
        result.push(&text[cursor..found.end()]);
        cursor = found.end();
    }
    if cursor < text.len() {
        result.push(&text[cursor..]);
    }
    result
}

pub fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    let value = value.replace('Z', "+00:00").replace(',', ".");
    let date_end = if value.as_bytes().get(4) == Some(&b'-') {
        10
    } else {
        8
    };
    let normalized = if value.len() > date_end && value.is_char_boundary(date_end) {
        let (date, rest) = value.split_at(date_end);
        let separator = rest.chars().next().unwrap().len_utf8();
        format!("{date}T{}", &rest[separator..])
    } else {
        value
    };
    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|time| time.to_utc())
        .or_else(|| {
            [
                "%Y-%m-%dT%H:%M:%S%.f%z",
                "%Y%m%dT%H%M%S%.f%z",
                "%Y-%m-%dT%H:%M%z",
                "%Y-%m-%dT%H:%M:%S%.f%:z",
            ]
            .iter()
            .find_map(|fmt| {
                DateTime::parse_from_str(&normalized, fmt)
                    .ok()
                    .map(|t| t.to_utc())
            })
        })
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y%m%dT%H%M%S%.f"]
                .iter()
                .find_map(|fmt| {
                    NaiveDateTime::parse_from_str(&normalized, fmt)
                        .ok()
                        .map(|t| t.and_utc())
                })
        })
        .or_else(|| {
            ["%Y-%m-%d", "%Y%m%d", "%G-W%V-%u", "%GW%V%u"]
                .iter()
                .find_map(|fmt| {
                    NaiveDate::parse_from_str(&normalized, fmt)
                        .ok()
                        .and_then(|date| date.and_hms_opt(0, 0, 0))
                        .map(|t| t.and_utc())
                })
        })
}

fn scalar(raw: &str) -> Result<&str> {
    let mut value = raw.trim();
    if value.is_empty() || value.starts_with(['{', '[', '&', '*', '!', '>', '|']) {
        return Err(Error::validation("unsupported frontmatter value"));
    }
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value = &value[1..value.len() - 1];
    } else if value == "\"" {
        value = "";
    }
    if value.contains(['\n', '\r']) {
        return Err(Error::validation("multiline frontmatter is forbidden"));
    }
    Ok(value)
}

pub fn parse(text: &str) -> Result<Document> {
    let rest = text
        .strip_prefix("---\n")
        .ok_or_else(|| Error::validation("frontmatter must start on byte zero"))?;
    let (front, body) = rest
        .split_once("\n---\n")
        .ok_or_else(|| Error::validation("unterminated frontmatter"))?;
    let mut meta = Metadata::new();
    for record in lines(front) {
        let record = record.trim_end_matches([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ]);
        let (key, raw) = record
            .split_once(':')
            .filter(|_| !record.starts_with([' ', '\t', '#']))
            .ok_or_else(|| Error::validation("invalid frontmatter syntax"))?;
        if !FIELDS.contains(&key) || meta.contains_key(key) {
            return Err(Error::validation("unknown or duplicate frontmatter key"));
        }
        let value = if key == "tags" {
            let inside = raw
                .trim()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| Error::validation("tags must be an inline list"))?
                .trim();
            let tags = if inside.is_empty() {
                Vec::new()
            } else {
                inside.split(',').map(scalar).collect::<Result<Vec<_>>>()?
            };
            json!(tags)
        } else {
            json!(scalar(raw)?)
        };
        meta.insert(key.to_owned(), value);
    }
    if FIELDS[..6].iter().any(|key| !meta.contains_key(*key)) {
        return Err(Error::validation("missing required frontmatter"));
    }
    if !ID.is_match(meta["id"].as_str().unwrap()) {
        return Err(Error::validation("invalid document id"));
    }
    if !SLUG.is_match(meta["slug"].as_str().unwrap()) {
        return Err(Error::validation("invalid document slug"));
    }
    for key in ["created", "updated"] {
        if timestamp(meta[key].as_str().unwrap()).is_none() {
            return Err(Error::validation(format!("invalid {key} timestamp")));
        }
    }
    Ok(Document {
        meta,
        body: body.to_owned(),
    })
}

pub fn render(meta: &Metadata, body: &str) -> Result<String> {
    if meta.keys().any(|key| !FIELDS.contains(&key.as_str()))
        || FIELDS[..6].iter().any(|key| !meta.contains_key(*key))
    {
        return Err(Error::validation("invalid frontmatter fields"));
    }
    let mut text = String::from("---\n");
    for key in FIELDS {
        let Some(value) = meta.get(key) else {
            continue;
        };
        text.push_str(key);
        text.push_str(": ");
        if key == "tags" {
            let tags = value
                .as_array()
                .ok_or_else(|| Error::validation("tags must be an inline list"))?;
            text.push('[');
            for (i, tag) in tags.iter().enumerate() {
                if i > 0 {
                    text.push_str(", ");
                }
                text.push_str(
                    tag.as_str()
                        .ok_or_else(|| Error::validation("invalid tag"))?,
                );
            }
            text.push(']');
        } else {
            text.push_str(
                value
                    .as_str()
                    .ok_or_else(|| Error::validation("invalid frontmatter value"))?,
            );
        }
        text.push('\n');
    }
    text.push_str("---\n");
    text.push_str(body.trim_start_matches('\n'));
    parse(&text)?;
    Ok(text)
}

fn line_number(body: &str, offset: usize) -> usize {
    body[..offset].bytes().filter(|&b| b == b'\n').count() + 1
}

pub fn links(body: &str) -> Vec<(&str, &str, usize)> {
    LINK.captures_iter(body)
        .map(|m| {
            let dst = m.name("destination").unwrap().as_str();
            let relation = m.name("relationship").map(|v| v.as_str());
            let line = line_number(body, m.get(0).unwrap().start());
            if let Some(legacy) = LEGACY_LINK.captures(dst) {
                return (
                    relation.unwrap_or(legacy.get(1).unwrap().as_str()),
                    legacy.get(2).unwrap().as_str(),
                    line,
                );
            }
            let target = dst
                .strip_prefix("brain/pages/")
                .map_or(dst, |v| v.strip_suffix(".md").unwrap_or(v));
            (relation.unwrap_or("related"), target, line)
        })
        .collect()
}

pub fn facts(body: &str) -> Vec<(&str, &str, &str, usize)> {
    FACT.captures_iter(body)
        .map(|m| {
            let field = |n| m.get(n).unwrap().as_str().trim();
            (
                field(1),
                field(2),
                field(3),
                line_number(body, m.get(0).unwrap().start()),
            )
        })
        .collect()
}

fn bounded<'a>(
    result: &mut Vec<Chunk<'a>>,
    heading: &'a str,
    heading_line: usize,
    body: &'a str,
    rows: &[&'a str],
    first: usize,
    mut offset: usize,
) {
    let mut start = first;
    let mut pending = offset;
    let mut size = 0;
    let chunk = |start_line, end_line, content| Chunk {
        heading,
        heading_line,
        start_line,
        end_line,
        body: content,
    };
    for (i, row) in rows.iter().enumerate() {
        let line = first + i;
        let len = row.chars().count();
        if size != 0 && size + len > MAX_CHUNK_CHARS {
            result.push(chunk(start, line - 1, &body[pending..offset]));
            size = 0;
        }
        if len > MAX_CHUNK_CHARS {
            let mut begin = 0;
            for (i, (end, _)) in row.char_indices().enumerate() {
                if i != 0 && i % MAX_CHUNK_CHARS == 0 {
                    result.push(chunk(line, line, &row[begin..end]));
                    begin = end;
                }
            }
            result.push(chunk(line, line, &row[begin..]));
        } else {
            if size == 0 {
                start = line;
                pending = offset;
            }
            size += len;
        }
        offset += row.len();
    }
    if size != 0 {
        result.push(chunk(start, first + rows.len() - 1, &body[pending..offset]));
    }
}

pub fn chunks(body: &str) -> Vec<Chunk<'_>> {
    let rows = lines(body);
    let mut result = Vec::new();
    let (mut heading, mut heading_line, mut i, mut offset) = ("", 0, 0, 0);
    while i < rows.len() {
        let line = rows[i].trim();
        if let Some(m) = HEADING.captures(line) {
            heading = m.get(1).unwrap().as_str().trim();
            heading_line = i + 1;
        } else if !line.is_empty() {
            let mut end = i + 1;
            while end < rows.len()
                && !rows[end].trim().is_empty()
                && !HEADING_START.is_match(rows[end].trim())
            {
                end += 1;
            }
            bounded(
                &mut result,
                heading,
                heading_line,
                body,
                &rows[i..end],
                i + 1,
                offset,
            );
            offset += rows[i..end].iter().map(|row| row.len()).sum::<usize>();
            i = end;
            continue;
        }
        offset += rows[i].len();
        i += 1;
    }
    if result.is_empty() {
        bounded(&mut result, heading, heading_line, body, &rows, 1, 0);
    }
    if result.is_empty() {
        result.push(Chunk {
            heading: "",
            heading_line: 0,
            start_line: 1,
            end_line: 1,
            body: "",
        });
    }
    result
}
