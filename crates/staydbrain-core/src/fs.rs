use crate::{Error, Result};
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

pub fn sha256(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data.as_ref()))
}

pub fn safe_relative(value: &str) -> Result<PathBuf> {
    let once = percent_decode_str(value).decode_utf8_lossy();
    let twice = percent_decode_str(&once).decode_utf8_lossy();
    let traversal = |text: &str| {
        text.contains('\\')
            || matches!(text, "." | "..")
            || Path::new(text)
                .components()
                .any(|p| matches!(p, Component::ParentDir))
    };
    if traversal(value)
        || (twice != value && (traversal(&twice) || Path::new(twice.as_ref()).is_absolute()))
    {
        return Err(Error::security("path_traversal"));
    }
    if value.is_empty() {
        return Err(Error::security("path_traversal"));
    }
    let path = Path::new(value);
    if path.is_absolute() || value.contains('\0') {
        return Err(Error::security("unsafe_path"));
    }
    Ok(path.components().collect())
}

pub fn resolved(path: &Path) -> Result<PathBuf> {
    if let Ok(path) = path.canonicalize() {
        return Ok(path);
    }
    let absolute = std::path::absolute(path)?;
    let mut current = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                current.pop();
            }
            Component::CurDir => {}
            _ => {
                current.push(part);
                match current.canonicalize() {
                    Ok(path) => current = path,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(current)
}

pub fn reject_symlink_chain(path: &Path, stop: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(stop)
        .map_err(|_| Error::security("path_outside_allowlist"))?;
    if relative
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(Error::security("path_outside_allowlist"));
    }
    for node in path.ancestors() {
        if node.is_symlink() {
            return Err(Error::security("symlink"));
        }
        if node == stop {
            return Ok(());
        }
    }
    Err(Error::security("path_outside_allowlist"))
}

/// Check the path before canonicalization, including ancestors erased by "..".
pub(crate) fn reject_source_symlinks(path: &Path) -> Result<()> {
    let absolute: PathBuf = std::path::absolute(path)?.components().collect();
    for node in absolute.ancestors() {
        if node.is_symlink() {
            return Err(Error::security("symlink"));
        }
    }
    Ok(())
}

pub(crate) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

pub(crate) fn unlink(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub fn open_read(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::validation("source is not a regular file"));
    }
    Ok(file)
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    open_read(path)?.read_to_end(&mut data)?;
    Ok(data)
}

pub fn utf8(data: &[u8]) -> Result<&str> {
    std::str::from_utf8(data).map_err(|_| Error::new("UnicodeDecodeError", "invalid UTF-8"))
}

pub fn read_text(path: &Path) -> Result<String> {
    Ok(utf8(&read(path)?)?
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

pub fn parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| Error::security("unsafe_path"))
}

pub fn atomic_write(path: &Path, data: impl AsRef<[u8]>, mode: u32) -> Result<()> {
    let dir = parent(path)?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temp.write_all(data.as_ref())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    sync_dir(dir)
}

pub fn append_durable(path: &Path, data: &[u8]) -> Result<()> {
    let dir = parent(path)?;
    fs::create_dir_all(dir)?;
    let existed = path.exists();
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::security("unsafe_path"));
    }
    file.write_all(data)?;
    file.sync_all()?;
    if !existed {
        sync_dir(dir)?;
    }
    Ok(())
}

pub(crate) fn lock_directory(path: &Path) -> Result<File> {
    directory_lock(path, libc::LOCK_EX)
}

pub(crate) fn lock_directory_shared(path: &Path) -> Result<File> {
    directory_lock(path, libc::LOCK_SH)
}

fn directory_lock(path: &Path, kind: libc::c_int) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    flock(file, kind)
}

pub(crate) fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    flock_file(file, libc::LOCK_EX)
}

pub(crate) fn lock_shared_if_present(path: &Path) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    flock_file(file, libc::LOCK_SH).map(Some)
}

fn flock_file(file: File, kind: libc::c_int) -> Result<File> {
    if !file.metadata()?.is_file() {
        return Err(Error::security("unsafe_path"));
    }
    flock(file, kind)
}

fn flock(file: File, kind: libc::c_int) -> Result<File> {
    loop {
        // The descriptor remains owned by File until the caller releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), kind) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
}
