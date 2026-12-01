//! Deterministic fault injection and a power-loss model, for tests only.
//!
//! Every disk mutation in the crate goes through [`crate::fsutil`], which calls
//! the hooks here. In non-test builds the hooks are empty and compile away.
//!
//! A simulator belongs to the thread that installed it, so parallel tests do not
//! interfere. Background threads started by the engine share their creator's
//! simulator (see [`inherit`] and [`adopt`]).
//!
//! Two different failures are modelled and must not be confused:
//!
//! * **Process crash**: the operation at the chosen index and every later one
//!   does not happen. Everything done before it stays visible, synced or not,
//!   because the operating system survives.
//! * **Power loss**: [`power_loss`] additionally rewinds the directory to what was
//!   explicitly made durable: file contents up to the last successful fsync, and
//!   directory entries as of the last successful directory fsync.
//!
//! The model is a deliberate simplification: it keeps either none or a prefix of
//! unsynced appended bytes, treats unsynced directory changes as all lost, and
//! does not model sector reordering, bit rot or lying hardware.

#[cfg(all(test, unix))]
pub(crate) use sim::*;

#[cfg(not(all(test, unix)))]
pub(crate) use stub::*;

/// Kind of disk operation (or named logical point) being attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(test, unix)), allow(dead_code))]
pub(crate) enum Op {
    Create,
    Write,
    Sync,
    SyncDir,
    Rename,
    Remove,
    Point,
}

#[cfg(not(all(test, unix)))]
mod stub {
    use super::Op;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    /// `Ok(Some(n))` asks the caller to write only `n` bytes and then fail.
    #[inline]
    pub(crate) fn check(_op: Op, _target: &str, _len: usize) -> io::Result<Option<usize>> {
        Ok(None)
    }

    #[inline]
    pub(crate) fn injected_error() -> io::Error {
        io::Error::other("injected fault")
    }

    /// The simulator of the current thread, to hand to a new one.
    #[inline]
    pub(crate) fn inherit() -> Inherited {
        Inherited
    }
    /// Use `inherited` on the current thread.
    #[inline]
    pub(crate) fn adopt(_inherited: Inherited) {}

    pub(crate) struct Inherited;

    #[inline]
    pub(crate) fn created(_file: &File) {}
    #[inline]
    pub(crate) fn synced(_file: &File) {}
    #[inline]
    pub(crate) fn sync_failed(_file: &File) {}
    #[inline]
    pub(crate) fn dir_synced(_dir: &Path) {}
    #[inline]
    pub(crate) fn unlinking(_path: &Path) {}
}

#[cfg(all(test, unix))]
mod sim {
    use super::Op;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs::{self, File};
    use std::io::{self, Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// What happens at the armed operation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        /// The process dies before the operation.
        Crash,
        /// A write is cut to `len * numerator / 4` bytes, then the process dies.
        /// Non-write operations behave like `Crash`.
        TornWrite(usize),
        /// The operation fails once; the process keeps running. A failed fsync
        /// also loses the unsynced data for good, as Linux may do.
        Error,
        /// From this operation on there is no space left: creating, writing,
        /// syncing and renaming fail until [`revive`]. Removing still works.
        /// The first failing write leaves part of its data behind.
        DiskFull,
    }

    fn needs_space(op: Op) -> bool {
        !matches!(op, Op::Remove | Op::Point)
    }

    /// How much unsynced appended data survives a power loss.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Unsynced {
        Lost,
        HalfKept,
        /// Like `Lost`, except that an unsynced rename of `MANIFEST` did reach the
        /// disk, ahead of every other unsynced directory change.
        ManifestRenameKept,
    }

    #[derive(Default)]
    pub(crate) struct Sim {
        root: PathBuf,
        events: Vec<(Op, String)>,
        synced_dirs: Vec<PathBuf>,
        armed: Option<(usize, Fault)>,
        dead: bool,
        // Durability state, keyed by inode number.
        durable_len: HashMap<u64, u64>,
        lost_ranges: HashMap<u64, Vec<(u64, u64)>>,
        /// Handles to unlinked files: keeps their bytes readable and their
        /// inode numbers from being reused.
        unlinked: HashMap<u64, File>,
        /// Durable directory entries of `root`.
        entries: HashMap<String, u64>,
        /// Whether `root` itself would survive a power loss.
        root_durable: bool,
    }

    thread_local! {
        static SIM: RefCell<Inherited> = const { RefCell::new(None) };
    }

    /// A handle to a simulator that threads can share.
    pub(crate) type Inherited = Option<Arc<Mutex<Sim>>>;

    pub(crate) fn inherit() -> Inherited {
        SIM.with(|s| s.borrow().clone())
    }

    pub(crate) fn adopt(inherited: Inherited) {
        SIM.with(|s| *s.borrow_mut() = inherited);
    }

    /// Uninstalls the simulator when dropped.
    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            SIM.with(|s| *s.borrow_mut() = None);
        }
    }

    fn with<T>(f: impl FnOnce(&mut Sim) -> T) -> Option<T> {
        let sim = inherit()?;
        let mut guard = sim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(f(&mut guard))
    }

    fn listing(dir: &Path) -> HashMap<String, u64> {
        let Ok(read) = fs::read_dir(dir) else {
            return HashMap::new();
        };
        read.filter_map(|entry| {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            meta.is_file()
                .then(|| (entry.file_name().to_string_lossy().into_owned(), meta.ino()))
        })
        .collect()
    }

    /// Treat what is on disk now as fully durable.
    fn snapshot_as_durable(sim: &mut Sim) {
        sim.root_durable = sim.root.is_dir();
        sim.entries = listing(&sim.root);
        sim.durable_len.clear();
        sim.lost_ranges.clear();
        sim.unlinked.clear();
        for (name, ino) in &sim.entries {
            if let Ok(meta) = fs::metadata(sim.root.join(name)) {
                sim.durable_len.insert(*ino, meta.len());
            }
        }
    }

    /// Start observing the database directory `root`.
    pub(crate) fn install(root: &Path) -> Guard {
        let mut sim = Sim {
            root: root.to_path_buf(),
            ..Sim::default()
        };
        snapshot_as_durable(&mut sim);
        adopt(Some(Arc::new(Mutex::new(sim))));
        Guard
    }

    /// Inject `fault` at operation number `index`, counting from now.
    pub(crate) fn arm(index: usize, fault: Fault) {
        with(|sim| {
            sim.events.clear();
            sim.armed = Some((index, fault));
        });
    }

    /// "Restart the process": disk operations work again, nothing is armed.
    pub(crate) fn revive() {
        with(|sim| {
            sim.dead = false;
            sim.armed = None;
            sim.events.clear();
        });
    }

    /// Operations attempted since the last `install`, `arm` or `revive`.
    pub(crate) fn events() -> Vec<(Op, String)> {
        with(|sim| sim.events.clone()).unwrap_or_default()
    }

    /// Every directory that was successfully synced since `install`.
    pub(crate) fn synced_dirs() -> Vec<PathBuf> {
        with(|sim| sim.synced_dirs.clone()).unwrap_or_default()
    }

    /// Rewind the directory to its durable state, then restart.
    pub(crate) fn power_loss(unsynced: Unsynced) {
        with(|sim| {
            let mut contents: HashMap<u64, Vec<u8>> = HashMap::new();
            for (ino, file) in &mut sim.unlinked {
                let mut bytes = Vec::new();
                file.seek(SeekFrom::Start(0)).expect("seek unlinked file");
                file.read_to_end(&mut bytes).expect("read unlinked file");
                contents.insert(*ino, bytes);
            }
            for (name, ino) in listing(&sim.root) {
                let bytes = fs::read(sim.root.join(&name)).expect("read live file");
                contents.insert(ino, bytes);
            }

            // Decide which directory entries survive before touching the files.
            let mut entries = sim.entries.clone();
            if unsynced == Unsynced::ManifestRenameKept {
                if let Some(&ino) = listing(&sim.root).get("MANIFEST") {
                    entries.insert("MANIFEST".to_string(), ino);
                }
            }

            if !sim.root_durable {
                let _ = fs::remove_dir_all(&sim.root);
            } else {
                for name in listing(&sim.root).keys() {
                    fs::remove_file(sim.root.join(name)).expect("clear directory");
                }
                for (name, ino) in &entries {
                    let data = contents.get(ino).cloned().unwrap_or_default();
                    let durable = sim.durable_len.get(ino).copied().unwrap_or(0) as usize;
                    let durable = durable.min(data.len());
                    let keep = match unsynced {
                        Unsynced::Lost | Unsynced::ManifestRenameKept => durable,
                        Unsynced::HalfKept => durable + (data.len() - durable) / 2,
                    };
                    let mut out = data[..keep].to_vec();
                    for &(start, end) in sim.lost_ranges.get(ino).into_iter().flatten() {
                        let end = (end as usize).min(out.len());
                        let start = (start as usize).min(end);
                        out[start..end].fill(0);
                    }
                    fs::write(sim.root.join(name), out).expect("restore file");
                }
            }
            snapshot_as_durable(sim);
            sim.dead = false;
            sim.armed = None;
            sim.events.clear();
        });
    }

    pub(crate) fn injected_error() -> io::Error {
        io::Error::other("injected fault")
    }

    pub(crate) fn check(op: Op, target: &str, len: usize) -> io::Result<Option<usize>> {
        with(|sim| {
            if sim.dead {
                return Err(injected_error());
            }
            let index = sim.events.len();
            sim.events.push((op, target.to_string()));
            if let Some((at, Fault::DiskFull)) = sim.armed {
                return match index {
                    _ if index < at || !needs_space(op) => Ok(None),
                    _ if index == at && op == Op::Write => Ok(Some(len / 2)),
                    _ => Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "injected: no space left",
                    )),
                };
            }
            match sim.armed {
                Some((at, fault)) if at == index => match fault {
                    Fault::Error => Err(injected_error()),
                    Fault::TornWrite(quarters) if op == Op::Write => {
                        sim.dead = true;
                        Ok(Some(len * quarters / 4))
                    }
                    // Handled above.
                    Fault::DiskFull => Ok(None),
                    Fault::Crash | Fault::TornWrite(_) => {
                        sim.dead = true;
                        Err(injected_error())
                    }
                },
                _ => Ok(None),
            }
        })
        .unwrap_or(Ok(None))
    }

    pub(crate) fn created(file: &File) {
        let Ok(meta) = file.metadata() else { return };
        with(|sim| {
            sim.durable_len.insert(meta.ino(), 0);
            sim.lost_ranges.remove(&meta.ino());
        });
    }

    pub(crate) fn synced(file: &File) {
        let Ok(meta) = file.metadata() else { return };
        with(|sim| {
            sim.durable_len.insert(meta.ino(), meta.len());
        });
    }

    /// A real failed fsync: the dirty bytes are dropped and a later successful
    /// fsync will not bring them back.
    pub(crate) fn sync_failed(file: &File) {
        let Ok(meta) = file.metadata() else { return };
        with(|sim| {
            if !sim.dead {
                let from = sim.durable_len.get(&meta.ino()).copied().unwrap_or(0);
                sim.lost_ranges
                    .entry(meta.ino())
                    .or_default()
                    .push((from, meta.len()));
            }
        });
    }

    pub(crate) fn dir_synced(dir: &Path) {
        with(|sim| {
            sim.synced_dirs.push(dir.to_path_buf());
            if dir == sim.root {
                sim.entries = listing(&sim.root);
            }
            if Some(dir) == sim.root.parent() {
                sim.root_durable = sim.root.is_dir();
            }
        });
    }

    pub(crate) fn unlinking(path: &Path) {
        let Ok(file) = File::open(path) else { return };
        let Ok(meta) = file.metadata() else { return };
        with(|sim| {
            sim.unlinked.insert(meta.ino(), file);
        });
    }
}
