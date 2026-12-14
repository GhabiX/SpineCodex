use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;

use crate::ARCHIVED_SESSIONS_SUBDIR;
use crate::RolloutItem;
use crate::SESSIONS_SUBDIR;
use crate::WriterLockGuard;
use crate::rollout_file_name::RolloutFileName;

const PENDING_SUFFIX_LEN: usize = 6;

pub(super) fn isolate(
    file: &mut File,
    path: &Path,
    guard: &WriterLockGuard,
    len: u64,
) -> io::Result<bool> {
    let Some((home, thread_id)) = guard.owner() else {
        return Ok(false);
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    if RolloutFileName::parse(name).is_none_or(|name| name.thread_id() != thread_id) {
        return Ok(false);
    }
    let home = fs::canonicalize(home)?;
    let canonical = fs::canonicalize(path)?;
    if canonical.file_name() != path.file_name()
        || ![SESSIONS_SUBDIR, ARCHIVED_SESSIONS_SUBDIR]
            .iter()
            .any(|root| canonical.starts_with(home.join(root)))
    {
        return Ok(false);
    }

    let original = file.metadata()?;
    if !same_single_link_file(&original, &fs::symlink_metadata(path)?) {
        return Ok(false);
    }
    if original.len() != len {
        return Err(io::Error::other(
            "rollout length changed during tail recovery",
        ));
    }
    let Some(start) = tail_start(file, len)? else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(start))?;
    let size = usize::try_from(len - start).map_err(io::Error::other)?;
    let mut tail = Vec::new();
    tail.try_reserve_exact(size).map_err(io::Error::other)?;
    tail.resize(size, 0);
    file.read_exact(&mut tail)?;
    if !incomplete_object(&tail) {
        return Ok(false);
    }

    file.seek(SeekFrom::Start(0))?;
    let mut header = Vec::new();
    BufReader::new(&mut *file).read_until(b'\n', &mut header)?;
    if !matches!(
        crate::parse_rollout_line_bytes(&header),
        Ok(crate::RolloutLine { item: RolloutItem::SessionMeta(meta), .. })
            if meta.meta.id == thread_id
    ) {
        return Ok(false);
    }

    let directory = backup_directory(&home, thread_id);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    check_directory(&directory)?;
    let backup = save_tail(&directory, name, start, &tail)?;
    File::open(&home)?.sync_all()?;
    file.seek(SeekFrom::Start(start - 1))?;
    let mut newline = [0];
    file.read_exact(&mut newline)?;
    if newline[0] != b'\n'
        || !bytes_match(file, &tail)?
        || fs::canonicalize(path)? != canonical
        || !same_single_link_file(&original, &fs::symlink_metadata(path)?)
    {
        return Err(io::Error::other("rollout changed during tail recovery"));
    }
    file.set_len(start)?;
    file.sync_all()?;
    tracing::warn!(path = %path.display(), backup = %backup.display(), "isolated incomplete rollout record");
    Ok(true)
}

// Key by thread, not by the current rollout location. Archive, restore, and
// compression can move or replace that location before the thread is deleted.
fn backup_directory(home: &Path, thread_id: ThreadId) -> PathBuf {
    home.join(format!(".rollout-tails-{thread_id}"))
}

fn check_directory(directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("rollout backup directory is not private"));
    }
    Ok(())
}

fn backup_owner(filename: &str) -> Option<ThreadId> {
    let (name, suffix) = filename.strip_prefix('.')?.split_once(".torn-tail-")?;
    let (offset, attempt) = suffix.split_once('-')?;
    offset.parse::<u64>().ok()?;
    if let Some(random) = attempt.strip_prefix("pending-") {
        if random.len() != PENDING_SUFFIX_LEN || !random.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
    } else {
        attempt.parse::<u64>().ok()?;
    }
    Some(RolloutFileName::parse(name)?.thread_id())
}

impl WriterLockGuard {
    /// Remove recovered fragments, including interrupted writes, during hard deletion.
    pub fn delete_rollout_tail_backups(&self) -> io::Result<()> {
        let (home, thread_id) = self
            .owner()
            .ok_or_else(|| io::Error::other("writer has no Codex home"))?;
        let directory = backup_directory(home, thread_id);
        match check_directory(&directory) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_name().to_str().and_then(backup_owner) != Some(thread_id)
                || !entry.file_type()?.is_file()
            {
                return Err(io::Error::other(
                    "unexpected entry in rollout backup directory",
                ));
            }
            paths.push(entry.path());
        }
        for path in paths {
            fs::remove_file(path)?;
        }
        fs::remove_dir(directory)?;
        File::open(home)?.sync_all()
    }
}

fn incomplete_object(tail: &[u8]) -> bool {
    if tail.trim_ascii_start().first() != Some(&b'{') {
        return false;
    }
    if std::str::from_utf8(tail).is_err() {
        return crate::compression::split_utf8_json_prefix_len(tail).is_some();
    }
    if !serde_json::from_slice::<serde_json::Value>(tail).is_err_and(|err| err.is_eof()) {
        return false;
    }
    // Serde can report EOF before validating all digits in an unfinished Unicode escape.
    if let Some(slash) = memchr::memrchr(b'\\', tail)
        && let Some(digits) = tail[slash + 1..].strip_prefix(b"u")
        && digits.len() < 4
        && !digits.iter().all(u8::is_ascii_hexdigit)
    {
        return tail[..slash]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            == 1;
    }
    true
}

fn same_single_link_file(original: &Metadata, current: &Metadata) -> bool {
    current.is_file()
        && original.nlink() == 1
        && current.nlink() == 1
        && current.dev() == original.dev()
        && current.ino() == original.ino()
        && current.len() == original.len()
        && current.mtime() == original.mtime()
        && current.mtime_nsec() == original.mtime_nsec()
}

fn tail_start(file: &mut File, mut end: u64) -> io::Result<Option<u64>> {
    let mut chunk = [0; 8192];
    while end > 0 {
        let size = end.min(chunk.len() as u64) as usize;
        end -= size as u64;
        file.seek(SeekFrom::Start(end))?;
        file.read_exact(&mut chunk[..size])?;
        if let Some(index) = memchr::memrchr(b'\n', &chunk[..size]) {
            return Ok(Some(end + index as u64 + 1));
        }
    }
    Ok(None)
}

fn save_tail(parent: &Path, name: &str, start: u64, tail: &[u8]) -> io::Result<PathBuf> {
    // A previous attempt can have published the backup before it shortened the rollout.
    for attempt in 0..u64::MAX {
        let backup = parent.join(format!(".{name}.torn-tail-{start}-{attempt}"));
        match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&backup)
        {
            Ok(mut existing) => {
                let metadata = existing.metadata()?;
                if !metadata.is_file() || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
                    return Err(io::Error::other(
                        "rollout tail backup is not a private file",
                    ));
                }
                if metadata.len() != tail.len() as u64 || !bytes_match(&mut existing, tail)? {
                    continue;
                }
                existing.sync_all()?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut pending = tempfile::Builder::new()
                    .prefix(&format!(".{name}.torn-tail-{start}-pending-"))
                    .rand_bytes(PENDING_SUFFIX_LEN)
                    .tempfile_in(parent)?;
                pending.write_all(tail)?;
                pending.as_file().sync_all()?;
                pending
                    .persist_noclobber(&backup)
                    .map_err(|err| err.error)?;
            }
            Err(err) => return Err(err),
        }
        File::open(parent)?.sync_all()?;
        return Ok(backup);
    }
    Err(io::Error::other(
        "could not allocate rollout tail backup name",
    ))
}

fn bytes_match(file: &mut File, expected: &[u8]) -> io::Result<bool> {
    let mut chunk = [0; 8192];
    for bytes in expected.chunks(chunk.len()) {
        file.read_exact(&mut chunk[..bytes.len()])?;
        if &chunk[..bytes.len()] != bytes {
            return Ok(false);
        }
    }
    Ok(file.read(&mut chunk[..1])? == 0)
}
