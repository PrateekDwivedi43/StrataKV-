//! Small filesystem helpers.

use std::io;
use std::path::Path;

/// Flush a directory's entries (file creations, renames) to stable storage.
///
/// On Unix this opens the directory and calls `fsync`. Other platforms do not
/// expose directory fsync through `std`, so this is a no-op there: file creation
/// durability across power loss is only guaranteed on Unix.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// The directory containing `path`, treating a bare file name as the current dir.
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}
