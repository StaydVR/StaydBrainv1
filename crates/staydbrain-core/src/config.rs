use crate::{Error, Result, fs, wire};
use chrono::NaiveTime;
use chrono_tz::Tz;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const DEFAULT_CONFIG: &str = include_str!("default-config.toml");

#[derive(Debug, Clone)]
pub struct Config {
    pub nightly_time: NaiveTime,
    pub nightly_timezone: Tz,
    pub nightly_timezone_name: String,
    pub max_ingest_bytes: usize,
    pub stale_after_days: i64,
    pub max_archive_files: usize,
    pub max_archive_bytes: usize,
    pub allowlisted_roots: Vec<PathBuf>,
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(".agent-brain/config.toml");
        if !path.is_file() || path.is_symlink() {
            return Err(Error::validation("missing or unsafe config; run init"));
        }
        fs::reject_symlink_chain(&path, root)?;
        if path.metadata()?.len() > 65_536 {
            return Err(Error::validation("config is too large"));
        }
        let raw: toml::Table = fs::read_text(&path)
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| Error::validation("invalid config"))?;
        if raw.keys().any(|key| {
            ![
                "version",
                "max_ingest_bytes",
                "stale_after_days",
                "max_archive_files",
                "max_archive_bytes",
                "allowlisted_roots",
                "nightly_time",
                "nightly_timezone",
            ]
            .contains(&key.as_str())
        }) {
            return Err(Error::validation("unknown config keys"));
        }
        let integer = |key: &str, default| {
            let value = match raw.get(key) {
                None => Some(default),
                Some(toml::Value::Integer(n)) => Some(*n),
                Some(toml::Value::String(s)) => s.trim().parse().ok(),
                Some(toml::Value::Boolean(b)) => Some(i64::from(*b)),
                Some(toml::Value::Float(n)) if n.is_finite() => Some(*n as i64),
                _ => None,
            };
            value.ok_or_else(|| Error::validation("invalid config"))
        };
        let version = integer("version", 1)?;
        let ingest = integer("max_ingest_bytes", 1_048_576)?;
        let stale = integer("stale_after_days", 90)?;
        let files = integer("max_archive_files", 256)?;
        let archive = integer("max_archive_bytes", 8_388_608)?;
        if version != 1
            || !(1..=64 * 1024 * 1024).contains(&ingest)
            || !(1..=36_500).contains(&stale)
            || !(1..=10_000).contains(&files)
            || !(ingest..=256 * 1024 * 1024).contains(&archive)
        {
            return Err(Error::validation("unsupported or invalid config values"));
        }
        let env_string = |env, key, default: &str| match std::env::var(env) {
            Ok(value) => value,
            Err(_) => raw
                .get(key)
                .map_or(default, |v| v.as_str().unwrap_or(""))
                .to_owned(),
        };
        let time = env_string("STAYDBRAIN_NIGHTLY_TIME", "nightly_time", "04:00");
        let nightly_time = NaiveTime::parse_from_str(&time, "%H:%M")
            .ok()
            .filter(|parsed| parsed.format("%H:%M").to_string() == time)
            .ok_or_else(|| Error::validation("invalid nightly time"))?;
        let nightly_timezone_name = env_string(
            "STAYDBRAIN_NIGHTLY_TIMEZONE",
            "nightly_timezone",
            "America/New_York",
        );
        let nightly_timezone = nightly_timezone_name
            .parse()
            .map_err(|_| Error::validation("invalid nightly timezone"))?;
        let mut allowlisted_roots = Vec::new();
        if let Some(roots) = raw.get("allowlisted_roots") {
            for item in roots
                .as_array()
                .ok_or_else(|| Error::validation("invalid config"))?
            {
                let candidate = PathBuf::from(item.as_str().unwrap_or(""));
                if !candidate.is_absolute() || candidate.is_symlink() || !candidate.is_dir() {
                    return Err(Error::validation(
                        "allowlisted roots must be absolute non-symlink paths",
                    ));
                }
                fs::reject_symlink_chain(&candidate, Path::new("/"))?;
                allowlisted_roots.push(candidate);
            }
        }
        Ok(Self {
            nightly_time,
            nightly_timezone,
            nightly_timezone_name,
            max_ingest_bytes: ingest as usize,
            stale_after_days: stale,
            max_archive_files: files as usize,
            max_archive_bytes: archive as usize,
            allowlisted_roots,
        })
    }
}

pub(crate) fn load_sources(root: &Path) -> Result<BTreeMap<String, Value>> {
    let path = root.join(".agent-brain/state/sources.json");
    fs::reject_symlink_chain(&path, root)?;
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let invalid = || Error::validation("invalid source registry");
    let data: BTreeMap<String, Value> =
        serde_json::from_slice(&fs::read(&path).map_err(|_| invalid())?).map_err(|_| invalid())?;
    if data.len() > 1_000 {
        return Err(invalid());
    }
    for source in data.values() {
        let root = Path::new(source["root"].as_str().ok_or_else(invalid)?);
        if source.as_object().is_none_or(|v| v.len() != 2)
            || !matches!(source["tier"].as_str(), Some("tracked" | "cache"))
            || !root.is_absolute()
        {
            return Err(invalid());
        }
        if root.exists() {
            fs::reject_symlink_chain(root, Path::new("/"))?;
        }
    }
    Ok(data)
}

pub(crate) fn save_sources(root: &Path, sources: BTreeMap<String, Value>) -> Result<()> {
    fs::atomic_write(
        &root.join(".agent-brain/state/sources.json"),
        wire::pretty_line(&serde_json::json!(sources)),
        0o600,
    )
}
