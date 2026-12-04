use crate::{
    Error, Result, fs,
    wire::{self, Profile},
};
use serde_json::{Value, json};
use std::{fs::File, path::Path};

pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

pub(crate) const LOCK_ERROR: &str = "AuditLockError";

fn writer_lock(control: &Path) -> Result<File> {
    let lock = control.join("audit.lock");
    fs::reject_symlink_chain(&lock, control)?;
    fs::lock(&lock)
}

pub(crate) fn initialize(control: &Path) -> Result<()> {
    let _writer = writer_lock(control)?;
    fs::sync_dir(control)
}

pub fn verify(control: &Path) -> Result<Value> {
    verify_inspecting(control, verify_locked)
}

fn verify_inspecting(control: &Path, inspect: impl Fn(&Path) -> Result<Value>) -> Result<Value> {
    let lock = control.join("audit.lock");
    let reader = || {
        fs::reject_symlink_chain(&lock, control)
            .and_then(|()| fs::lock_shared_if_present(&lock))
            .map_err(|_| Error::new(LOCK_ERROR, "audit lock cannot be acquired"))
    };
    if let Some(_shared) = reader()? {
        return inspect(control);
    }

    // Reopen even after a failed snapshot. A first append can create the
    // lock and change the log or head while this legacy read is in progress.
    let snapshot = inspect(control);
    if let Some(_shared) = reader()? {
        return inspect(control);
    }
    snapshot
}

fn verify_locked(control: &Path) -> Result<Value> {
    let log_path = control.join("audit.jsonl");
    let head_path = control.join("state/audit-head.json");
    for path in [&log_path, &head_path] {
        fs::reject_symlink_chain(path, control)?;
    }
    let mut entries = Vec::new();
    let mut previous = GENESIS.to_owned();
    if log_path.exists() {
        let data = fs::read(&log_path).map_err(|_| Error::validation("audit log is unreadable"))?;
        for (i, line) in data.split_terminator_lf().enumerate() {
            let mut entry: Value = serde_json::from_slice(line)
                .map_err(|_| Error::validation("audit log is malformed"))?;
            let fields = [
                "seq",
                "at",
                "action",
                "object_hash",
                "detail",
                "prev_hash",
                "event_hash",
            ];
            if entry.as_object().is_none_or(|obj| {
                obj.len() != fields.len() || fields.iter().any(|f| !obj.contains_key(*f))
            }) || entry["seq"] != i + 1
            {
                return Err(Error::validation("audit log sequence is invalid"));
            }
            let claimed = entry.as_object_mut().unwrap().remove("event_hash").unwrap();
            let computed = fs::sha256(wire::encode(&entry, Profile::Compact));
            if entry["prev_hash"] != previous || claimed != computed {
                return Err(Error::validation("audit log hash chain is invalid"));
            }
            previous = computed;
            entry["event_hash"] = claimed;
            entries.push(entry);
        }
    }
    if head_path.exists() {
        let head: Value = fs::read(&head_path)
            .ok()
            .filter(|bytes| bytes.is_ascii())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| Error::validation("audit head is malformed"))?;
        if head != json!({"seq": entries.len(), "event_hash": previous}) {
            return Err(Error::validation(
                "audit truncation or head tampering detected",
            ));
        }
    } else if !entries.is_empty() {
        return Err(Error::validation("audit head is missing"));
    }
    Ok(json!({"ok":true, "entries":entries, "head":previous}))
}

pub fn append(
    control: &Path,
    at: &str,
    action: &str,
    object_hash: &str,
    detail: Value,
) -> Result<Value> {
    let _lock = writer_lock(control)?;
    let state = verify_locked(control)?;
    let mut entry = json!({"seq":state["entries"].as_array().unwrap().len()+1,
        "at":at,"action":action,"object_hash":object_hash,"detail":detail,"prev_hash":state["head"]});
    entry["event_hash"] = json!(fs::sha256(wire::encode(&entry, Profile::Compact)));
    fs::append_durable(
        &control.join("audit.jsonl"),
        (wire::encode(&entry, Profile::Compact) + "\n").as_bytes(),
    )?;
    fs::atomic_write(
        &control.join("state/audit-head.json"),
        wire::pretty_line(&json!({"seq":entry["seq"],"event_hash":entry["event_hash"]})),
        0o600,
    )?;
    Ok(entry)
}

trait Lines {
    fn split_terminator_lf(&self) -> impl Iterator<Item = &[u8]>;
}
impl Lines for [u8] {
    fn split_terminator_lf(&self) -> impl Iterator<Item = &[u8]> {
        let count = self.iter().filter(|&&byte| byte == b'\n').count()
            + usize::from(!self.is_empty() && !self.ends_with(b"\n"));
        self.split(|&byte| byte == b'\n').take(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn first_writer_invalidates_successful_and_torn_unlocked_reads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let reference = root.join("committed");
        std::fs::create_dir_all(reference.join("state")).unwrap();
        let entry = append(
            &reference,
            "2026-12-03T08:00:00Z",
            "fixture",
            "digest",
            json!({}),
        )
        .unwrap();
        let paths = |control: &Path| {
            (
                control.join("audit.jsonl"),
                control.join("state/audit-head.json"),
            )
        };
        let (original_log, original_head) = paths(&reference);
        let log_data = fs::read(&original_log).unwrap();
        let head_data = fs::read(&original_head).unwrap();

        for torn in [false, true] {
            let legacy = root.join(if torn { "torn" } else { "stale" });
            std::fs::create_dir_all(legacy.join("state")).unwrap();
            let attempts = Cell::new(0);
            let result = verify_inspecting(&legacy, |control| {
                let count = attempts.get();
                attempts.set(count + 1);
                if count != 0 {
                    return verify_locked(control);
                }
                assert!(!control.join("audit.lock").exists());
                let snapshot = (!torn).then(|| verify_locked(control));
                let _writer = writer_lock(control)?;
                let (log, head) = paths(control);
                fs::append_durable(&log, &log_data)?;
                let snapshot = snapshot.unwrap_or_else(|| {
                    let result = verify_locked(control);
                    assert!(result.is_err());
                    result
                });
                fs::atomic_write(&head, &head_data, 0o600)?;
                snapshot
            })
            .unwrap();
            assert_eq!(attempts.get(), 2);
            assert_eq!(result["entries"], json!([entry]));
        }
    }
}
