//! Filesystem helpers. **Every disk mutation in the crate goes through here**, so
//! that tests can inject faults and model power loss (see [`crate::fault`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::fault::{self, Op};

/// Last path component, used to label operations.
fn label(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

pub(crate) fn create_dir_all(path: &Path) -> io::Result<()> {
    fault::check(Op::Create, label(path), 0)?;
    fs::create_dir_all(path)
}

/// Open `path` with `options` for an operation that may create or truncate it.
pub(crate) fn create_file(path: &Path, options: &OpenOptions) -> io::Result<File> {
    fault::check(Op::Create, label(path), 0)?;
    let file = options.open(path)?;
    fault::created(&file);
    Ok(file)
}

/// `write_all`, labelled `target` for fault injection.
pub(crate) fn write_all(writer: &mut impl Write, target: &str, bytes: &[u8]) -> io::Result<()> {
    if let Some(partial) = fault::check(Op::Write, target, bytes.len())? {
        writer.write_all(&bytes[..partial])?;
        writer.flush()?;
        return Err(fault::injected_error());
    }
    writer.write_all(bytes)
}

/// `fdatasync`.
pub(crate) fn sync_data(file: &File, target: &str) -> io::Result<()> {
    sync_with(file, target, File::sync_data)
}

/// `fsync` (data and metadata).
pub(crate) fn sync_all(file: &File, target: &str) -> io::Result<()> {
    sync_with(file, target, File::sync_all)
}

fn sync_with(file: &File, target: &str, sync: fn(&File) -> io::Result<()>) -> io::Result<()> {
    if let Err(err) = fault::check(Op::Sync, target, 0) {
        fault::sync_failed(file);
        return Err(err);
    }
    sync(file)?;
    fault::synced(file);
    Ok(())
}

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fault::check(Op::Rename, label(to), 0)?;
    fault::unlinking(to);
    fs::rename(from, to)
}

pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    fault::check(Op::Remove, label(path), 0)?;
    fault::unlinking(path);
    fs::remove_file(path)
}

/// A named point between disk operations where a crash can be injected.
pub(crate) fn crash_point(name: &'static str) -> Result<()> {
    fault::check(Op::Point, name, 0)
        .map(|_| ())
        .map_err(Error::io("reaching a crash point"))
}

/// Flush a directory's entries (file creations, renames, removals) to stable
/// storage.
///
/// On Unix this opens the directory and calls `fsync`. Other platforms do not
/// expose directory fsync through `std`, so this is a no-op there: durability of
/// file creation and renaming across power loss is only provided on Unix.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    fault::check(Op::SyncDir, label(dir), 0)?;
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    fault::dir_synced(dir);
    Ok(())
}

/// The directory containing `path`, treating a bare file name as the current dir.
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// `path` with `.tmp` appended: where a file is built before being published.
pub(crate) fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

/// Atomically replace `path` with `bytes`: write a temporary sibling, fsync it,
/// rename over `path`, then fsync the directory.
///
/// After a crash `path` holds either the old content or the new, never a mixture
/// (given POSIX atomic rename on one filesystem). If this returns `Err`, which of
/// the two is in place, and whether the rename is durable, is unknown.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    let mut file = create_file(&tmp, &options).map_err(Error::io("creating temporary file"))?;
    write_all(&mut file, label(path), bytes).map_err(Error::io("writing temporary file"))?;
    sync_all(&file, label(path)).map_err(Error::io("syncing temporary file"))?;
    drop(file);
    rename(&tmp, path).map_err(Error::io("publishing file"))?;
    sync_dir(parent_dir(path)).map_err(Error::io("syncing directory"))?;
    Ok(())
}

/// Files in `dir` named `<digits>.<extension>`, ordered by number.
pub(crate) fn list_numbered_files(dir: &Path, extension: &str) -> Result<Vec<(u64, PathBuf)>> {
    let suffix = format!(".{extension}");
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(Error::io("listing database directory"))? {
        let entry = entry.map_err(Error::io("reading directory entry"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(suffix.as_str()) else {
            continue;
        };
        if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(number) = stem.parse::<u64>() {
            found.push((number, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

/// Whether `name` is a temporary file this engine creates: `MANIFEST.tmp`,
/// `<digits>.sst.tmp` or `<digits>.wal.tmp`.
fn is_engine_tmp_file(name: &str) -> bool {
    let Some(target) = name.strip_suffix(".tmp") else {
        return false;
    };
    let numbered = |extension: &str| {
        target
            .strip_suffix(extension)
            .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
    };
    target == "MANIFEST" || numbered(".sst") || numbered(".wal")
}

/// Delete the engine's leftover temporary files (unpublished builds from a
/// crash). Other files, whatever their names, are never touched. Returns how many
/// were removed.
pub(crate) fn remove_tmp_files(dir: &Path) -> Result<usize> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(Error::io("listing database directory"))? {
        let entry = entry.map_err(Error::io("reading directory entry"))?;
        let is_tmp = entry.file_name().to_str().is_some_and(is_engine_tmp_file);
        if is_tmp && entry.path().is_file() {
            found.push(entry.path());
        }
    }
    // Deterministic order, so fault-injection runs are reproducible.
    found.sort();
    for path in &found {
        remove_file(path).map_err(Error::io("removing temporary file"))?;
    }
    Ok(found.len())
}
