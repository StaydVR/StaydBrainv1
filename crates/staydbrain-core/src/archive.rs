use crate::{Brain, Error, Result, fs, markdown};
use chrono::{Datelike, Timelike};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use walkdir::WalkDir;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

impl Brain {
    pub fn export_archive(&self, destination: &Path) -> Result<Value> {
        self.require()?;
        let destination = std::path::absolute(destination)?;
        let parent = fs::parent(&destination)?;
        if destination.exists() || destination.is_symlink() || parent.is_symlink() {
            return Err(Error::validation(
                "export destination already exists or is unsafe",
            ));
        }
        let mut files = Vec::new();
        for entry in WalkDir::new(&self.brain_dir).follow_root_links(false) {
            let entry =
                entry.map_err(|_| Error::validation("cannot enumerate canonical content"))?;
            if entry.file_type().is_file() {
                files.push(entry.into_path());
            }
        }
        files.push(self.control.join("config.toml"));
        files.sort();
        let mut temp = tempfile::Builder::new()
            .prefix(".agent-brain-export-")
            .suffix(".zip")
            .tempfile_in(parent)?;
        let mut archive = ZipWriter::new(temp.as_file_mut());
        let now = self.now().with_timezone(&chrono::Local);
        let stamp = zip::DateTime::from_date_and_time(
            now.year() as u16,
            now.month() as u8,
            now.day() as u8,
            now.hour() as u8,
            now.minute() as u8,
            now.second() as u8,
        )
        .unwrap_or_default();
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o600)
            .last_modified_time(stamp);
        for path in &files {
            let relative = path
                .strip_prefix(&self.root)
                .unwrap()
                .to_str()
                .ok_or_else(|| Error::security("unsafe_path"))?;
            fs::reject_symlink_chain(path, &self.root)?;
            archive.start_file(relative, options).map_err(zip_error)?;
            archive.write_all(&fs::read(path)?)?;
        }
        archive.finish().map_err(zip_error)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&destination).map_err(|e| e.error)?;
        fs::sync_dir(parent)?;
        Ok(json!({"path":destination,"files":files.len()}))
    }

    pub fn import_archive(&self, archive_path: &Path) -> Result<Value> {
        let _writer = self.writer_lock()?;
        if archive_path.is_symlink() || !archive_path.is_file() {
            return Err(Error::security("unsafe_archive"));
        }
        let config = self.config()?;
        let mut source = fs::open_read(archive_path)?;
        let count = member_count(&mut source)?;
        if count > config.max_archive_files as u64 {
            return Err(Error::security("archive_file_count_exceeded"));
        }
        let mut archive = ZipArchive::new(source).map_err(zip_error)?;
        // The ZIP reader indexes by name and collapses duplicate entries.
        if archive.len() as u64 != count {
            return Err(Error::security("archive_duplicate_path"));
        }
        let mut staged = Vec::new();
        let mut names = HashSet::new();
        let mut total = 0u64;
        let mut count = 0;
        for i in 0..archive.len() {
            let file = archive.by_index_raw(i).map_err(zip_error)?;
            let relative = fs::safe_relative(file.name().trim_end_matches('/'))?;
            if !names.insert(file.name().to_owned()) {
                return Err(Error::security("archive_duplicate_path"));
            }
            if !matches!(
                file.unix_mode().unwrap_or(0) & 0o170000,
                0 | 0o100000 | 0o040000
            ) {
                return Err(Error::security("archive_unsafe_file_type"));
            }
            if file.encrypted() {
                return Err(Error::security("archive_encrypted"));
            }
            let size = file.size();
            total = total.saturating_add(size);
            count += usize::from(!file.is_dir());
            if size > config.max_ingest_bytes as u64 || total > config.max_archive_bytes as u64 {
                return Err(Error::security("archive_size_exceeded"));
            }
            if file.compressed_size() != 0
                && size > 1_048_576
                && size > file.compressed_size().saturating_mul(100)
            {
                return Err(Error::security("archive_compression_ratio"));
            }
            if file.is_dir()
                || !relative.starts_with("brain")
                || relative
                    .extension()
                    .is_none_or(|e| !e.eq_ignore_ascii_case("md"))
            {
                continue;
            }
            drop(file);
            let mut file = archive.by_index(i).map_err(zip_error)?;
            let mut data = Vec::new();
            (&mut file)
                .take(size + 1)
                .read_to_end(&mut data)
                .map_err(|_| Error::validation("invalid archive"))?;
            if data.len() as u64 != size {
                return Err(Error::security("archive_size_mismatch"));
            }
            let digest = self.scan(&data)?;
            let doc = markdown::parse(fs::utf8(&data)?)?;
            let target = self.root.join(relative);
            fs::reject_symlink_chain(&target, &self.root)?;
            if target.exists() {
                return Err(Error::validation("import would overwrite existing content"));
            }
            staged.push((target, data, doc, digest));
        }
        let existing = self.parsed()?;
        let mut ids: HashSet<_> = existing.iter().map(|p| p.doc.field("id")).collect();
        let mut slugs: HashSet<_> = existing.iter().map(|p| p.doc.field("slug")).collect();
        let mut paths: HashSet<_> = existing.iter().map(|p| &p.path).collect();
        for (target, _, doc, _) in &staged {
            if !ids.insert(doc.field("id"))
                || !slugs.insert(doc.field("slug"))
                || !paths.insert(target)
            {
                return Err(Error::validation(
                    "import contains duplicate document id, slug, or path",
                ));
            }
        }
        let mut written = Vec::new();
        let import = (|| -> Result<()> {
            for (target, data, _, _) in &staged {
                fs::atomic_write(target, data, 0o600)?;
                written.push(target);
            }
            self.sync_locked(false)?;
            Ok(())
        })();
        if let Err(error) = import {
            for path in written.into_iter().rev() {
                std::fs::remove_file(path)?;
                fs::sync_dir(fs::parent(path)?)?;
            }
            self.sync_locked(false).map_err(|_| {
                Error::validation("import failed and rollback index restoration failed")
            })?;
            return Err(error);
        }
        let mut digests: Vec<_> = staged
            .iter()
            .map(|(_, _, _, digest)| digest.as_str())
            .collect();
        digests.sort_unstable();
        self.audit(
            "import",
            &fs::sha256(digests.concat()),
            json!({"files":staged.len()}),
        )?;
        Ok(json!({"imported":staged.len(),"archive_files":count}))
    }
}

fn zip_error(error: zip::result::ZipError) -> Error {
    if matches!(error,zip::result::ZipError::UnsupportedArchive(message) if message == zip::result::ZipError::PASSWORD_REQUIRED)
    {
        Error::security("archive_encrypted")
    } else {
        Error::validation("invalid archive")
    }
}

// Read the declared member count before passing the archive to the ZIP parser,
// which otherwise allocates from that count and silently coalesces duplicate names.
fn member_count(source: &mut std::fs::File) -> Result<u64> {
    let invalid = || Error::validation("invalid archive");
    let length = source.metadata()?.len();
    let tail_size = length.min(65_535 + 22 + 20) as usize;
    source.seek(SeekFrom::End(-(tail_size as i64)))?;
    let mut tail = vec![0; tail_size];
    source.read_exact(&mut tail)?;
    let end = tail
        .windows(4)
        .enumerate()
        .rfind(|(i, bytes)| {
            *bytes == b"PK\x05\x06"
                && i + 22 <= tail.len()
                && i + 22 + u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize <= tail.len()
        })
        .map(|(i, _)| i)
        .ok_or_else(invalid)?;
    let count = u16::from_le_bytes([tail[end + 10], tail[end + 11]]);
    if end >= 20 && &tail[end - 20..end - 16] == b"PK\x06\x07" {
        let offset = u64::from_le_bytes(tail[end - 12..end - 4].try_into().unwrap());
        let end_offset = length - tail_size as u64 + end as u64;
        if offset > end_offset.saturating_sub(76) {
            return Err(invalid());
        }
        source.seek(SeekFrom::Start(offset))?;
        let mut record = [0; 56];
        source.read_exact(&mut record).map_err(|_| invalid())?;
        if &record[..4] != b"PK\x06\x06" {
            return Err(invalid());
        }
        return Ok(u64::from_le_bytes(record[32..40].try_into().unwrap()));
    }
    Ok(u64::from(count))
}
