use crate::{Result, fs, wire::pretty_line};
use serde_json::{Value, json};
use std::{path::Path, process::Command};
use walkdir::WalkDir;

const HOME: &str = "AGENT-BRAIN.md";
const SETTINGS: &str = ".obsidian/app.json";
fn portable() -> Value {
    json!({"alwaysUpdateLinks":false,"newFileFolderPath":"brain/pages","newFileLocation":"folder","useMarkdownLinks":false})
}
fn safe(root: &Path) -> bool {
    let path = root.join(SETTINGS);
    fs::reject_symlink_chain(&path, root).is_ok()
        && fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|v| v == portable())
}

pub(crate) fn initialize(root: &Path) -> Result<()> {
    for (file, content) in [
        (SETTINGS, pretty_line(&portable())),
        (HOME, include_str!("obsidian-home.md").to_owned()),
    ] {
        let path = root.join(file);
        fs::reject_symlink_chain(&path, root)?;
        if !path.exists() {
            fs::atomic_write(&path, content, 0o644)?;
        }
    }
    let ignore = root.join(".gitignore");
    fs::reject_symlink_chain(&ignore, root)?;
    let mut existing = if ignore.exists() {
        fs::read_text(&ignore)?
    } else {
        String::new()
    };
    let missing: Vec<_> = [".agent-brain/", ".obsidian/*", "!.obsidian/app.json"]
        .into_iter()
        .filter(|rule| !existing.lines().any(|line| line == *rule))
        .collect();
    if !missing.is_empty() {
        if !existing.is_empty() && !existing.ends_with('\n') {
            existing.push('\n');
        }
        existing.push_str("# Agent Brain private runtime and Obsidian local state\n");
        existing.push_str(&missing.join("\n"));
        existing.push('\n');
        fs::atomic_write(&ignore, existing, 0o644)?;
    }
    Ok(())
}

pub(crate) fn inspect(root: &Path) -> Value {
    let regular = |path: &str| root.join(path).is_file() && !root.join(path).is_symlink();
    json!({"vault_path":root,"portable_settings_path":SETTINGS,"portable_settings_exists":regular(SETTINGS),
    "portable_settings_safe":safe(root),"home_path":HOME,"home_exists":regular(HOME),
    "canonical_memory_root":root.join("brain"),"derived_runtime_root":root.join(".agent-brain"),
    "instructions":[
        "Open the repository root as an Obsidian vault; do not open only the brain directory.",
        "Treat brain/ as canonical and .agent-brain/ as private, derived, and gitignored.",
        "Review Markdown changes with Git and run agent-brain sync after manual edits.",
        "Keep personal vaults separate; import notes only through the allowlisted ingest gate."
    ]})
}

pub(crate) fn doctor(root: &Path) -> (Vec<&'static str>, Value) {
    let mut linked: Vec<_> = WalkDir::new(root.join(".obsidian"))
        .follow_root_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|d| d.file_type().is_symlink())
        .map(|d| {
            d.path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    linked.sort();
    let mut tracked: Vec<_> = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--", ".obsidian"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            out.stdout
                .split(|&b| b == 0)
                .filter(|b| !b.is_empty() && *b != SETTINGS.as_bytes())
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .collect()
        })
        .unwrap_or_default();
    tracked.sort();
    let mut issues = Vec::new();
    if !linked.is_empty() {
        issues.push("unsafe_obsidian_symlink");
    }
    if !tracked.is_empty() {
        issues.push("tracked_obsidian_workspace_or_device_state");
    }
    let safe = safe(root);
    if root.join(SETTINGS).exists() && !safe {
        issues.push("obsidian_portable_settings_unsafe");
    }
    (
        issues,
        json!({"obsidian_symlinks":linked,"obsidian_tracked_private_state":tracked,
        "obsidian_portable_settings":if safe { "ok" } else { "missing_or_modified" }}),
    )
}
