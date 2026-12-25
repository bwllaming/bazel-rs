//! Standalone spawns in the persistent execution root X (B103,
//! docs/LOCAL_EXECROOT.md; X is prepared by crate::execroot::plant).
//!
//! Genuine runs a `standalone`/`local` spawn in its one execution root
//! (LocalSpawnRunner): sources through the workspace symlink forest,
//! repository files through `external/<repo>` links, generated inputs where
//! their producers wrote them in `bazel-out/`, a tool's runfiles in a real
//! `<tool>.runfiles` directory of symlinks (SymlinkTreeHelper). Natively
//! outputs live in per-action cache entries, so before such a spawn runs
//! [`materialize_inputs`] places what it reads in X:
//!
//! * a generated file: a hardlink of its store inode (never a write into an
//!   existing X file: a temporary renamed into place); distinct artifacts
//!   with one content get distinct inodes (the store's distinct copies,
//!   `cas/<digest>-<mode>.<n>`, ordinals per command, as staging does:
//!   "Distinct artifacts, distinct inodes", docs/HARDLINK_STAGING.md);
//! * a tree artifact: a REAL directory of such hardlinks (B102: `find`
//!   does not descend a starting-point symlink);
//! * an `actions.symlink` alias: a symlink to its target's X path;
//! * a tool's runfiles: a real directory of symlinks — generated entries
//!   to `X/<exec path>`, sources to the workspace, repository files to
//!   their tree files — like genuine's runfiles tree;
//! * `external/<repo>`: a link to the repository's directory this command
//!   uses (a published tree, a mutable slot, the embedded tools).
//!
//! Sources need nothing (the forest reaches them). Every declared input is
//! still verified without being staged — sources like live source links
//! (an unsettled one is hashed again after the process), repository files
//! like tree links, generated files by their X inode — with the same
//! messages. Each X path is placed once per command (per-command done-set,
//! striped locks). [`prepare_outputs`] removes the declared outputs and
//! forces real parent directories before the spawn (AbstractAction
//! .deleteOutputs, ActionOutputDirectoryHelper); [`relink_published`] puts
//! the published outputs back in X afterwards.

use super::*;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

/// What X holds at a path this command placed.
#[derive(Clone)]
enum Placed {
    /// A regular file: the store file `store` (a blob or a distinct copy)
    /// of `artifact` (the published output it presents), its inode state.
    File {
        artifact: PathBuf,
        store: PathBuf,
        device: u64,
        state: InodeState,
    },
    /// A real directory of a tree artifact ([`PlacedTree`]).
    Tree(Arc<PlacedTree>),
    /// A symlink with this text.
    Link(PathBuf),
    /// A real runfiles directory (its device and inode) and every
    /// directory of it ([`Directories`]).
    Runfiles {
        device: u64,
        inode: u64,
        directories: Directories,
    },
    /// An output this command's spawn published, put back at its path
    /// ([`relink_published`]): a placement the output tree keeps, which an
    /// input placement checks again (its distinct inodes).
    Relinked {
        source: PathBuf,
        placement: PublishedPlacement,
    },
}

/// Every directory of a placed tree or runfiles directory, the placement
/// itself first (`""`): its path below the placement, inode and
/// modification time. An entry added, removed or renamed anywhere in the
/// placement moves its directory's time ([`still_directories`]).
type Directories = Arc<Vec<(PathBuf, u64, (i64, i64))>>;

/// A tree artifact this command placed in X, compactly (no path per file):
/// every directory of it — the placement itself first, then in path order
/// (a parent before its children) — with its inode and modification time,
/// and every file, grouped by directory, with its store file and its state
/// at placement.
pub(super) struct PlacedTree {
    /// The published tree it presents.
    source: PathBuf,
    /// The store (`cas/`) its files are linked from.
    cas: PathBuf,
    device: u64,
    directories: Box<[PlacedDirectory]>,
    files: Box<[PlacedTreeFile]>,
    /// The directories' and files' names.
    names: Box<[u8]>,
    /// Whether every directory's modification and change time were
    /// settled (at least the racy margin old, on a filesystem stamped by
    /// this host's clock) when a check found the whole placement —
    /// directories and files — unchanged: from then on any change of an
    /// entry moves its directory's times, and the directories alone are
    /// checked ([`PlacedTree::still_in_place`]).
    settled: std::sync::atomic::AtomicBool,
    /// The files (their places in path order) a check after a process
    /// found changed ([`PlacedTree::modifications`]): every spawn that took
    /// this placement reports them too — its own check may no longer see
    /// the change (the store file removed, then made again as another inode
    /// by a placement meanwhile) — and it is never taken again.
    damaged: Mutex<Vec<u32>>,
    damaged_any: std::sync::atomic::AtomicBool,
}

/// A directory of a [`PlacedTree`].
struct PlacedDirectory {
    /// Its parent's index (the placement itself: its own).
    parent: u32,
    /// Its name in the parent (empty for the placement itself).
    name: NameRange,
    inode: u64,
    mtime: (i64, i64),
    /// Its change time (review NIT 3): no process can set it, so a file
    /// replaced or removed and the directory's modification time put back
    /// (`cp -a`, `rsync -a`, `tar x` of the published tree) still shows.
    ctime: (i64, i64),
    /// Its files, a range of [`PlacedTree::files`].
    files: std::ops::Range<u32>,
}

/// A file of a [`PlacedTree`]: its name in its directory, its place among
/// the tree's files in path order, its store file (`cas/<digest>-<mode>`,
/// or the `ordinal`th distinct copy) and its state at placement.
struct PlacedTreeFile {
    name: NameRange,
    order: u32,
    digest: Sha256Digest,
    mode: u32,
    ordinal: u32,
    state: InodeState,
}

/// What a directory of a [`PlacedTree`] is identified by: device, inode,
/// modification and change time (the platform's field types made uniform:
/// `st_dev` is 32-bit on macOS).
struct DirectoryState {
    device: u64,
    inode: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl DirectoryState {
    fn of(stat: &rustix::fs::Stat) -> Self {
        let (state, ctime) = stat_inode_state(stat);
        DirectoryState {
            device: crate::platform::stat_dev(stat),
            inode: state.inode,
            mtime: state.mtime,
            ctime,
        }
    }
}

/// A name in [`PlacedTree::names`].
#[derive(Clone, Copy)]
struct NameRange {
    start: u32,
    len: u32,
}

/// A tree file being placed ([`Placer::tree`]).
struct WantedTreeFile<'a> {
    relative: &'a PathBuf,
    input: &'a Input,
    ordinal: u32,
    store: PathBuf,
    metadata: fs::Metadata,
}

/// A placed tree a spawn reads ([`Staging::trees`]): its X path, its
/// placement, and its place among the staged files (the check's messages
/// keep the inputs' order).
pub(super) struct StagedTree {
    pub(super) name: PathBuf,
    placed: Arc<PlacedTree>,
    pub(super) position: usize,
}

impl StagedTree {
    /// The tree's files that changed since they were placed (each by its
    /// path relative to the tree), in path order; a changed store file is
    /// removed ([`check_staged`]'s rule for a blob).
    pub(super) fn modifications(&self, x: &Path) -> Vec<PathBuf> {
        self.placed.modifications(&x.join(&self.name))
    }
}

/// Whether a modification time is at least the racy margin
/// (crate::digest_memo::RACY_MARGIN) older than `start`
/// ([`modified_before_margin`]): any change from `start` on stamps a later
/// one, at every timestamp granularity up to the margin.
fn time_settled((seconds, nanoseconds): (i64, i64), start: SystemTime) -> bool {
    u64::try_from(seconds)
        .ok()
        .and_then(|seconds| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(
                seconds,
                u32::try_from(nanoseconds.clamp(0, 999_999_999)).unwrap_or(0),
            ))
        })
        .and_then(|time| time.checked_add(crate::digest_memo::RACY_MARGIN))
        .is_some_and(|time| time <= start)
}

impl PlacedTree {
    fn name(&self, range: NameRange) -> &OsStr {
        let start = range.start as usize;
        OsStr::from_bytes(&self.names[start..start + range.len as usize])
    }

    /// The path of directory `index` relative to the placement.
    fn directory_path(&self, index: usize) -> PathBuf {
        let mut names = Vec::new();
        let mut at = index;
        while at != 0 {
            names.push(self.name(self.directories[at].name));
            at = self.directories[at].parent as usize;
        }
        names.iter().rev().collect()
    }

    /// The store file of `file`.
    fn store(&self, file: &PlacedTreeFile) -> PathBuf {
        match file.ordinal {
            0 => self.cas.join(format!("{}-{:o}", file.digest, file.mode)),
            ordinal => self
                .cas
                .join(format!("{}-{:o}.{ordinal}", file.digest, file.mode)),
        }
    }

    /// Visit the placement at `target` directory by directory (in order,
    /// each opened below its parent, never through a link): `visit` gets
    /// each directory's index and its descriptor, or `None` when it cannot
    /// be opened (nor any directory below it); it returns false to stop.
    fn walk(&self, target: &Path, mut visit: impl FnMut(usize, Option<&fs::File>) -> bool) {
        // The open directories from the placement down to the last one
        // (each opened below its parent, never through a link:
        // crate::dir_stamps::open_directory).
        let mut open: Vec<(usize, Option<fs::File>)> = Vec::new();
        for index in 0..self.directories.len() {
            let fd = if index == 0 {
                crate::dir_stamps::open_directory(None, target).ok()
            } else {
                let parent = self.directories[index].parent as usize;
                while open.last().is_some_and(|(at, _)| *at != parent) {
                    open.pop();
                }
                match open.last() {
                    Some((_, Some(parent))) => crate::dir_stamps::open_directory(
                        Some(parent),
                        Path::new(self.name(self.directories[index].name)),
                    )
                    .ok(),
                    _ => None,
                }
            };
            if !visit(index, fd.as_ref()) {
                return;
            }
            open.push((index, fd));
        }
    }

    /// Record the tree just placed (or kept) at `target` for `source`:
    /// every directory — `directories` and those above its files — and
    /// file as X shows them now.
    fn record(
        target: &Path,
        source: &Path,
        cas: &Path,
        directories: &BTreeSet<PathBuf>,
        wanted: &[WantedTreeFile],
    ) -> Result<Self, Failure> {
        let mut paths: BTreeSet<&Path> = BTreeSet::new();
        paths.insert(Path::new(""));
        for directory in directories {
            paths.extend(
                directory
                    .ancestors()
                    .filter(|path| !path.as_os_str().is_empty()),
            );
        }
        for file in wanted {
            if let Some(parent) = file.relative.parent() {
                paths.extend(
                    parent
                        .ancestors()
                        .filter(|path| !path.as_os_str().is_empty()),
                );
            }
        }
        let index: FxHashMap<&Path, u32> = paths
            .iter()
            .enumerate()
            .map(|(at, path)| (*path, u32::try_from(at).unwrap_or(u32::MAX)))
            .collect();
        let mut names: Vec<u8> = Vec::new();
        let push_name = |names: &mut Vec<u8>, name: &OsStr| {
            let start = u32::try_from(names.len()).unwrap_or(u32::MAX);
            names.extend_from_slice(name.as_bytes());
            NameRange {
                start,
                len: u32::try_from(name.len()).unwrap_or(u32::MAX),
            }
        };
        // Each directory's files in path order (their order among all).
        let mut by_directory: Vec<Vec<(u32, &WantedTreeFile)>> = vec![Vec::new(); paths.len()];
        for (order, file) in wanted.iter().enumerate() {
            let parent = file.relative.parent().unwrap_or(Path::new(""));
            let at = index.get(parent).copied().unwrap_or(0) as usize;
            by_directory[at].push((u32::try_from(order).unwrap_or(u32::MAX), file));
        }
        let mut placed_directories = Vec::with_capacity(paths.len());
        let mut files = Vec::with_capacity(wanted.len());
        for (at, path) in paths.iter().enumerate() {
            let parent = path
                .parent()
                .and_then(|parent| index.get(parent).copied())
                .unwrap_or(0);
            let name = push_name(&mut names, path.file_name().unwrap_or_default());
            let first = u32::try_from(files.len()).unwrap_or(u32::MAX);
            for (order, file) in &by_directory[at] {
                files.push(PlacedTreeFile {
                    name: push_name(&mut names, file.relative.file_name().unwrap_or_default()),
                    order: *order,
                    digest: file.input.digest,
                    mode: blob_mode(file.input),
                    ordinal: file.ordinal,
                    // Filled in from X below.
                    state: InodeState {
                        inode: 0,
                        size: 0,
                        mtime: (0, 0),
                        mode: 0,
                    },
                });
            }
            placed_directories.push(PlacedDirectory {
                parent,
                name,
                inode: 0,
                mtime: (0, 0),
                ctime: (0, 0),
                files: first..u32::try_from(files.len()).unwrap_or(u32::MAX),
            });
        }
        let mut tree = PlacedTree {
            source: source.to_path_buf(),
            cas: cas.to_path_buf(),
            device: 0,
            directories: placed_directories.into_boxed_slice(),
            files: files.into_boxed_slice(),
            names: names.into_boxed_slice(),
            settled: std::sync::atomic::AtomicBool::new(false),
            damaged: Mutex::new(Vec::new()),
            damaged_any: std::sync::atomic::AtomicBool::new(false),
        };
        // What X shows now.
        let mut directory_states = Vec::with_capacity(tree.directories.len());
        let mut file_states = Vec::with_capacity(tree.files.len());
        let mut failed: Option<PathBuf> = None;
        tree.walk(target, |at, fd| {
            let inspected = fd.and_then(|fd| rustix::fs::fstat(fd).ok());
            let Some(stat) = inspected else {
                failed = Some(target.join(tree.directory_path(at)));
                return false;
            };
            directory_states.push(DirectoryState::of(&stat));
            let directory = &tree.directories[at];
            for file in &tree.files[directory.files.start as usize..directory.files.end as usize] {
                let name = tree.name(file.name);
                match fd.and_then(|fd| {
                    rustix::fs::statat(fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok()
                }) {
                    Some(stat) => file_states.push(stat_inode_state(&stat).0),
                    None => {
                        failed = Some(target.join(tree.directory_path(at)).join(name));
                        return false;
                    }
                }
            }
            true
        });
        if let Some(path) = failed {
            return Err(Failure::Error(format!(
                "cannot inspect '{}': not as placed",
                path.display()
            )));
        }
        tree.device = directory_states.first().map_or(0, |state| state.device);
        for (directory, state) in tree.directories.iter_mut().zip(directory_states) {
            directory.inode = state.inode;
            directory.mtime = state.mtime;
            directory.ctime = state.ctime;
        }
        for (file, state) in tree.files.iter_mut().zip(file_states) {
            file.state = state;
        }
        // Recorded as X shows it now: settled when every directory's times
        // are (a tree kept from an earlier command; one built here has just
        // been made, moved and sealed).
        if tree.directories_settled(SystemTime::now()) && local_clock_device(tree.device, target) {
            tree.settled.store(true, Ordering::Release);
        }
        Ok(tree)
    }

    /// Whether X at `target` still shows the placement: every directory a
    /// real directory of this device with its inode, modification and
    /// change time (review S2: an entry added, removed, renamed or replaced
    /// in it moves those times; review NIT 3: a modification time put back
    /// leaves the change time moved) and, until the placement is settled
    /// ([`PlacedTree::settled`]), every file in its state — a change within
    /// the timestamp granularity of a directory's recorded times need not
    /// move them (racy git). Files changed in place (`chmod` and a write:
    /// no directory moves) are found after each process
    /// ([`PlacedTree::modifications`]); a placement found damaged there is
    /// never taken again.
    fn still_in_place(&self, target: &Path) -> bool {
        self.still_in_place_at(target, SystemTime::now())
    }

    /// Whether every directory's modification and change time are settled
    /// at `start` ([`time_settled`]).
    fn directories_settled(&self, start: SystemTime) -> bool {
        self.directories.iter().all(|directory| {
            time_settled(directory.mtime, start) && time_settled(directory.ctime, start)
        })
    }

    /// [`PlacedTree::still_in_place`] by a check starting at `start`.
    fn still_in_place_at(&self, target: &Path, start: SystemTime) -> bool {
        if self.damaged_any.load(Ordering::Acquire) {
            return false;
        }
        let settled = self.settled.load(Ordering::Acquire);
        let mut still = true;
        self.walk(target, |at, fd| {
            let directory = &self.directories[at];
            let Some(fd) = fd else {
                still = false;
                return false;
            };
            still = rustix::fs::fstat(fd).is_ok_and(|stat| {
                let now = DirectoryState::of(&stat);
                now.device == self.device
                    && now.inode == directory.inode
                    && now.mtime == directory.mtime
                    && now.ctime == directory.ctime
            });
            if still && !settled {
                still = self.files[directory.files.start as usize..directory.files.end as usize]
                    .iter()
                    .all(|file| {
                        rustix::fs::statat(
                            fd,
                            self.name(file.name),
                            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                        )
                        .is_ok_and(|stat| {
                            crate::platform::stat_dev(&stat) == self.device
                                && stat_inode_state(&stat).0 == file.state
                        })
                    });
            }
            still
        });
        if still
            && !settled
            && self.directories_settled(start)
            && local_clock_device(self.device, target)
        {
            self.settled.store(true, Ordering::Release);
        }
        still
    }

    /// The files of the placement at `target` that changed since they were
    /// placed, in path order, as [`check_staged`] judges a staged blob: the
    /// file at its path in the placed state, or (another file there) its
    /// store file still in that state, is unchanged; a changed one's store
    /// file is removed.
    fn modifications(&self, target: &Path) -> Vec<PathBuf> {
        let mut modified: Vec<(u32, PathBuf)> = Vec::new();
        // (Found changed by another spawn's check: changed for this one
        // too, whatever its path and store file show now.)
        let known: FxHashSet<u32> = if self.damaged_any.load(Ordering::Acquire) {
            self.damaged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .copied()
                .collect()
        } else {
            FxHashSet::default()
        };
        self.walk(target, |at, fd| {
            let directory = &self.directories[at];
            for file in &self.files[directory.files.start as usize..directory.files.end as usize] {
                let name = self.name(file.name);
                // (The store file's path only when the file at its path is
                // another, or changed.)
                let stored = || {
                    fs::symlink_metadata(self.store(file))
                        .ok()
                        .map(|metadata| inode_state(&metadata))
                        .filter(|state| state.inode == file.state.inode)
                };
                let current = fd
                    .and_then(|fd| {
                        rustix::fs::statat(fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok()
                    })
                    .map(|stat| stat_inode_state(&stat).0)
                    .filter(|state| state.inode == file.state.inode)
                    .or_else(stored);
                if current.is_some_and(|current| current != file.state) {
                    // Marked damaged before its store file goes: a holder
                    // checking meanwhile, which may no longer find the
                    // change once the store file is gone, reports it.
                    self.mark_damaged(file.order);
                    if stored().is_some() {
                        let store = self.store(file);
                        forget_produced(&store);
                        let _ = fs::remove_file(&store);
                    }
                    modified.push((file.order, self.directory_path(at).join(name)));
                } else if known.contains(&file.order) {
                    modified.push((file.order, self.directory_path(at).join(name)));
                }
            }
            true
        });
        modified.sort_by_key(|(order, _)| *order);
        modified.into_iter().map(|(_, path)| path).collect()
    }

    /// File `order` of the placement found changed ([`PlacedTree::damaged`]).
    fn mark_damaged(&self, order: u32) {
        let mut damaged = self.damaged.lock().unwrap_or_else(|e| e.into_inner());
        if !damaged.contains(&order) {
            damaged.push(order);
        }
        self.damaged_any.store(true, Ordering::Release);
    }

    /// The heap bytes it holds (P11 profile).
    fn footprint(&self) -> usize {
        self.source.capacity()
            + self.cas.capacity()
            + self.names.len()
            + self.directories.len() * std::mem::size_of::<PlacedDirectory>()
            + self.files.len() * std::mem::size_of::<PlacedTreeFile>()
    }
}

/// The per-command state: what each X path holds (by its path relative to
/// X), and the distinct artifacts of each content in the order they were
/// first placed (their ordinals).
struct CommandState {
    done: Shards<FxHashMap<PathBuf, Placed>>,
    /// Per content: each distinct artifact's ordinal (in the order first
    /// placed: the number of artifacts of the content before it), by the
    /// artifact's [`artifact_key`].
    ordinals: Mutex<FxHashMap<(Sha256Digest, u32), FxHashMap<u128, u32>>>,
    /// The action entries whose outputs are placed as producer siblings.
    siblings: Mutex<FxHashSet<PathBuf>>,
}

static STATE: RwLock<Option<Arc<CommandState>>> = RwLock::new(None);

fn state() -> Arc<CommandState> {
    if let Some(state) = STATE.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Arc::clone(state);
    }
    let mut slot = STATE.write().unwrap_or_else(|e| e.into_inner());
    Arc::clone(slot.get_or_insert_with(|| {
        Arc::new(CommandState {
            done: Shards::new(),
            ordinals: Mutex::default(),
            siblings: Mutex::default(),
        })
    }))
}

/// A new command's execution phase (crate::execroot::plant): nothing is
/// known of X.
pub fn reset() {
    *STATE.write().unwrap_or_else(|e| e.into_inner()) = None;
    forget_leftovers();
}

impl CommandState {
    fn get(&self, path: &Path) -> Option<Placed> {
        self.done
            .of(path)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    fn set(&self, path: &Path, placed: Placed) {
        self.done
            .of(path)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), placed);
    }

    fn forget(&self, path: &Path) {
        self.done
            .of(path)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }

    /// The ordinal of `input`'s artifact among the distinct artifacts of
    /// its content placed in X by this command: 0 for the first.
    fn ordinal(&self, input: &Input) -> usize {
        let key = artifact_key(&input.path);
        let mut ordinals = self.ordinals.lock().unwrap_or_else(|e| e.into_inner());
        let artifacts = ordinals
            .entry((input.digest, blob_mode(input)))
            .or_default();
        if let Some(ordinal) = artifacts.get(&key) {
            return *ordinal as usize;
        }
        let ordinal = artifacts.len();
        artifacts.insert(key, u32::try_from(ordinal).unwrap_or(u32::MAX));
        ordinal
    }
}

/// An artifact's identity among the ordinals (P11: its published path's
/// SHA-256, 128 bits of it, instead of the path: a placed artifact cost a
/// path, ~0.2 KB, for the rest of the command; two of a command's artifacts
/// share a key with a probability below 1e-25, and only their distinct
/// inodes would then be one).
fn artifact_key(path: &Path) -> u128 {
    let hash: [u8; 32] = Sha256::digest(path.as_os_str().as_bytes()).into();
    let mut low = [0u8; 16];
    low.copy_from_slice(&hash[..16]);
    u128::from_le_bytes(low)
}

/// The lock of an X path (its stripe), held while it is placed.
fn placing(path: &Path) -> std::sync::MutexGuard<'static, ()> {
    // Many stripes: a tree's placement holds its stripe while its files
    // are linked, which other paths should not wait for.
    static STRIPES: [Mutex<()>; 1024] = [const { Mutex::new(()) }; 1024];
    let stripe = usize::try_from(crate::digest_memo::path_hash(path)).unwrap_or(0) % 1024;
    let since = std::time::Instant::now();
    let guard = STRIPES[stripe].lock().unwrap_or_else(|e| e.into_inner());
    prof::add(prof::LOCK_WAIT, since);
    guard
}

/// What the output tree (crate::output_tree) may keep at `exec` for the
/// published output `source`: what this command placed there for it, when
/// it is still there (a distinct copy of a file, a real tree or runfiles
/// directory).
pub fn placement(exec: &Path, source: &Path) -> Option<PublishedPlacement> {
    let state = STATE.read().unwrap_or_else(|e| e.into_inner()).clone()?;
    match state.get(exec)? {
        Placed::File {
            artifact,
            device,
            state,
            ..
        } if artifact == source => Some(PublishedPlacement::File {
            device,
            inode: state.inode,
        }),
        Placed::Tree(tree) if tree.source == source => Some(PublishedPlacement::Tree {
            device: tree.device,
            inode: tree.directories[0].inode,
        }),
        Placed::Relinked {
            source: published,
            placement,
        } if published == source => Some(placement),
        // A tool's runfiles directory: this command's mapping of the
        // runfiles tree published at `source` (one per exec path).
        Placed::Runfiles { device, inode, .. } => Some(PublishedPlacement::Tree { device, inode }),
        _ => None,
    }
}

/// [`placement`]: a regular file or a real tree directory of this device
/// and inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishedPlacement {
    File { device: u64, inode: u64 },
    Tree { device: u64, inode: u64 },
}

/// Counters of `PERF-STAGE local-execroot` (crate::action::report_staging):
/// spawns, files placed, files kept, links placed, trees placed, runfiles
/// directories placed, fallbacks to a work directory, microseconds.
pub(super) static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const SPAWNS: usize = 0;
const FILES: usize = 1;
const KEPT: usize = 2;
const LINKS: usize = 3;
const TREES: usize = 4;
const RUNFILES: usize = 5;
pub(super) const FALLBACKS: usize = 6;
const MICROS: usize = 7;

fn count(slot: usize) {
    COUNTS[slot].fetch_add(1, Ordering::Relaxed);
}

/// P11 profile (`PERF-STAGE local-execroot-parts`, BAZEL_RS_TIMING): where
/// the placement time goes (microseconds) and how often.
pub(super) mod prof {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub(in crate::action) const NAMES: [&str; 28] = [
        "resolve",
        "file_hit",
        "file_slow",
        "link",
        "tree_hit",
        "tree_miss_check",
        "tree_ensure",
        "tree_holds",
        "tree_build",
        "tree_record",
        "runfile_outside",
        "runfiles_dir_hit",
        "runfiles_dir_slow",
        "repository",
        "source",
        "link_check",
        "siblings",
        "lock_wait",
        "materialize",
        "names",
        "prepare_outputs",
        "relink",
        "after_concurrent",
        "tree_lock",
        "tree_check_settled",
        "tree_check_unsettled",
        "ensure_blob",
        "ensure_copy",
    ];
    pub(in crate::action) static MICROS: [AtomicU64; 28] = [const { AtomicU64::new(0) }; 28];
    pub(in crate::action) static CALLS: [AtomicU64; 28] = [const { AtomicU64::new(0) }; 28];
    /// Extra counts: tree files checked by the shortcut, tree files placed
    /// or kept on the slow path, runfiles entries handled, siblings placed.
    pub(in crate::action) static EXTRA: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    /// Trees whose files resolve to another published tree than their
    /// origin (an alias, `actions.symlink` to a tree) and their files.
    pub(in crate::action) const X_ALIAS_TREES: usize = 4;
    pub(in crate::action) const X_ALIAS_TREE_FILES: usize = 5;
    pub(in crate::action) const X_TREE_HIT_FILES: usize = 0;
    pub(in crate::action) const X_TREE_SLOW_FILES: usize = 1;
    pub(in crate::action) const X_RUNFILE_ENTRIES: usize = 2;
    pub(in crate::action) const X_SIBLINGS: usize = 3;
    pub(in crate::action) fn add(slot: usize, since: std::time::Instant) {
        MICROS[slot].fetch_add(
            u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        CALLS[slot].fetch_add(1, Ordering::Relaxed);
    }
    pub(in crate::action) fn extra(slot: usize, n: u64) {
        EXTRA[slot].fetch_add(n, Ordering::Relaxed);
    }
    pub(in crate::action) const RESOLVE: usize = 0;
    pub(in crate::action) const FILE_HIT: usize = 1;
    pub(in crate::action) const FILE_SLOW: usize = 2;
    pub(in crate::action) const LINK: usize = 3;
    pub(in crate::action) const TREE_HIT: usize = 4;
    pub(in crate::action) const TREE_MISS_CHECK: usize = 5;
    pub(in crate::action) const TREE_ENSURE: usize = 6;
    pub(in crate::action) const TREE_HOLDS: usize = 7;
    pub(in crate::action) const TREE_BUILD: usize = 8;
    pub(in crate::action) const TREE_RECORD: usize = 9;
    pub(in crate::action) const RUNFILE_OUTSIDE: usize = 10;
    pub(in crate::action) const RUNFILES_DIR_HIT: usize = 11;
    pub(in crate::action) const RUNFILES_DIR_SLOW: usize = 12;
    pub(in crate::action) const REPOSITORY: usize = 13;
    pub(in crate::action) const SOURCE: usize = 14;
    pub(in crate::action) const LINK_CHECK: usize = 15;
    pub(in crate::action) const SIBLINGS: usize = 16;
    pub(in crate::action) const LOCK_WAIT: usize = 17;
    pub(in crate::action) const MATERIALIZE: usize = 18;
    pub(in crate::action) const NAMES_BIND: usize = 19;
    pub(in crate::action) const PREPARE_OUTPUTS: usize = 20;
    pub(in crate::action) const RELINK: usize = 21;
    pub(in crate::action) const AFTER_CONCURRENT: usize = 22;
    pub(in crate::action) const TREE_LOCK: usize = 23;
    pub(in crate::action) const TREE_CHECK_SETTLED: usize = 24;
    pub(in crate::action) const TREE_CHECK_UNSETTLED: usize = 25;
    pub(in crate::action) const ENSURE_BLOB: usize = 26;
    pub(in crate::action) const ENSURE_COPY: usize = 27;
}

/// P11 profile: the per-command records' footprint (entries, estimated
/// heap bytes, tree files recorded).
pub(super) fn state_footprint() -> (usize, usize, usize) {
    let Some(state) = STATE.read().unwrap_or_else(|e| e.into_inner()).clone() else {
        return (0, 0, 0);
    };
    let (mut entries, mut bytes, mut tree_files) = (0usize, 0usize, 0usize);
    let path = |p: &PathBuf| p.capacity();
    for shard in state.done.all() {
        let map = shard.read().unwrap_or_else(|e| e.into_inner());
        bytes +=
            map.capacity() * (std::mem::size_of::<PathBuf>() + std::mem::size_of::<Placed>() + 8);
        for (key, placed) in map.iter() {
            entries += 1;
            bytes += path(key);
            bytes += match placed {
                Placed::File {
                    artifact, store, ..
                } => path(artifact) + path(store),
                Placed::Tree(tree) => {
                    tree_files += tree.files.len();
                    tree.footprint()
                }
                Placed::Link(text) => path(text),
                Placed::Runfiles { directories, .. } => directories
                    .iter()
                    .map(|(p, _, _)| path(p) + 40)
                    .sum::<usize>(),
                Placed::Relinked { source, .. } => path(source),
            };
        }
    }
    let ordinals = state.ordinals.lock().unwrap_or_else(|e| e.into_inner());
    for artifacts in ordinals.values() {
        bytes += artifacts.capacity() * (16 + 4 + 1);
    }
    (entries, bytes, tree_files)
}

/// A failure to place an input that X cannot present (the caller falls
/// back to a per-action work directory) or a hard error.
enum Failure {
    Unsupported,
    Error(String),
}

/// [`Failure::Unsupported`]; `BAZEL_RS_DEBUG_LOCAL_EXECROOT=1` names the
/// place that decided it.
fn unsupported(site: u32) -> Failure {
    if std::env::var_os("BAZEL_RS_DEBUG_LOCAL_EXECROOT").is_some_and(|value| value == "1") {
        crate::note!("bazel-rs: local execroot: unsupported input ({site})");
    }
    Failure::Unsupported
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Error(error)
    }
}

/// Place the spawn's inputs in X ([`self`]) and verify every declared
/// input, returning what to check after the process; `Ok(None)` when an
/// input cannot be presented in X (the caller stages a work directory).
pub(super) fn materialize_inputs(
    local: &crate::execroot::LocalRoot,
    cas: &Path,
    root: &Path,
    spawn: &Action,
    inputs: &BTreeMap<PathBuf, Staged>,
) -> Result<Option<Staging>, String> {
    let clock = std::time::Instant::now();
    // Before anything is placed: what this spawn may use from now on is kept
    // while it runs ([`retire`]).
    let running = RunningSpawn::enter();
    let _ensured = EnsuredDirectories::enter();
    let _real = RealDirectories::enter();
    let mut placer = Placer {
        local,
        cas,
        root,
        state: state(),
        staged: Vec::new(),
        trees: Vec::new(),
        staged_trees: FxHashMap::default(),
        live: Vec::new(),
        links: Vec::new(),
        concurrent: None,
        repositories: FxHashMap::default(),
        externals: FxHashMap::default(),
    };
    let placed = placer.run(spawn, inputs);
    COUNTS[MICROS].fetch_add(
        u64::try_from(clock.elapsed().as_micros()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    match placed {
        Ok(()) => {
            count(SPAWNS);
            let mut clock = std::time::Instant::now();
            let since = std::time::Instant::now();
            let names = sibling_names::bind_staged(root, &placer.staged);
            prof::add(prof::NAMES_BIND, since);
            staging_part(PART_NAMES, &mut clock);
            Ok(Some(Staging {
                files: placer.staged,
                trees: placer.trees,
                _running: Some(running),
                names,
                live: placer.live,
                links: placer.links,
                concurrent: placer.concurrent,
            }))
        }
        Err(Failure::Unsupported) => {
            count(FALLBACKS);
            Ok(None)
        }
        Err(Failure::Error(error)) => Err(error),
    }
}

/// A runfile's link: its target, once the artifact it names is placed.
enum RunfileEntry {
    Link(PathBuf),
    Empty,
}

struct Placer<'a> {
    local: &'a crate::execroot::LocalRoot,
    cas: &'a Path,
    root: &'a Path,
    state: Arc<CommandState>,
    /// What the check after the process verifies; a change fails the
    /// action (generated and store inputs).
    staged: Vec<StagedFile>,
    /// The tree artifacts among them, each checked file by file after the
    /// process like `staged` ([`check_staging`]), at its place among them;
    /// each one's index by its X path (a tree an alias names and the spawn
    /// reads directly too is checked once).
    trees: Vec<StagedTree>,
    staged_trees: FxHashMap<PathBuf, usize>,
    /// Live sources: a change keeps the result from being persisted.
    live: Vec<StagedFile>,
    /// Inputs reached through links: X path, the file it must resolve to.
    links: Vec<(PathBuf, PathBuf)>,
    /// The first input that was not the keyed file when placed.
    concurrent: Option<PathBuf>,
    /// Each repository's directory among this spawn's inputs.
    repositories: FxHashMap<OsString, PathBuf>,
    /// Each repository's `external/<repository>` link this spawn checked:
    /// the directory it links.
    externals: FxHashMap<OsString, PathBuf>,
}

impl Placer<'_> {
    fn run(&mut self, spawn: &Action, inputs: &BTreeMap<PathBuf, Staged>) -> Result<(), Failure> {
        let resolve_since = std::time::Instant::now();
        // The unresolved source of each destination (its first mapping, as
        // prepare keeps it).
        let mut origins: FxHashMap<&Path, &Path> = FxHashMap::default();
        for (source, destination) in &spawn.inputs {
            origins
                .entry(destination.as_path())
                .or_insert(source.as_path());
        }
        let roots: Vec<&Path> = spawn
            .extra
            .runfiles_roots
            .iter()
            .map(PathBuf::as_path)
            .collect();
        let mut runfiles: BTreeMap<&Path, Vec<(PathBuf, RunfileEntry)>> = BTreeMap::new();
        let mut forest: FxHashSet<&OsStr> = FxHashSet::default();
        let mut resolved: Vec<(&PathBuf, &Staged, PathBuf)> = Vec::with_capacity(inputs.len());
        for (name, input) in inputs {
            let origin = match origins.get(name.as_path()) {
                Some(origin) => absolute_input(origin)
                    .map_err(|e| io_error("cannot resolve input", origin, e))?,
                None => return Err(unsupported(2)),
            };
            resolved.push((name, input, origin));
        }
        // Each repository's directory, from the inputs that name a file of
        // it at its own relative path (a file reached through a link of the
        // repository, `bin/python3 -> python3.11`, resolves elsewhere).
        for (name, input, origin) in &resolved {
            let Staged::File(file) = input else {
                continue;
            };
            let below = match roots
                .iter()
                .find(|root| name.starts_with(root) && name != *root)
            {
                Some(root) => name.strip_prefix(root).ok(),
                None => name.strip_prefix("external").ok(),
            };
            let Some(below) = below else {
                continue;
            };
            let mut components = below.components();
            let (Some(Component::Normal(repository)), relative) =
                (components.next(), components.as_path())
            else {
                continue;
            };
            if repository == "_main" || relative.as_os_str().is_empty() {
                continue;
            }
            if self.repositories.contains_key(repository) {
                continue;
            }
            let directory =
                if repository_tree_file(self.root, &file.path) || live_source(self.root, file) {
                    strip_suffix(&file.path, relative)
                } else {
                    None
                }
                .or_else(|| {
                    (!origin.starts_with(self.root.join("cas"))
                        && !published_output(Some(self.root), origin))
                    .then(|| strip_suffix(origin, relative))
                    .flatten()
                });
            if let Some(directory) = directory {
                self.repositories
                    .insert(repository.to_os_string(), directory.to_path_buf());
            }
        }
        prof::add(prof::RESOLVE, resolve_since);
        for (name, input, origin) in resolved {
            let origin = origin.as_path();
            if let Some(runfiles_root) = roots
                .iter()
                .find(|runfiles_root| name.starts_with(runfiles_root) && name != *runfiles_root)
            {
                let entry = self.runfile(name, runfiles_root, input, origin)?;
                let relative = name
                    .strip_prefix(runfiles_root)
                    .expect("below the runfiles root")
                    .to_path_buf();
                runfiles
                    .entry(runfiles_root)
                    .or_default()
                    .push((relative, entry));
                continue;
            }
            let mut components = name.components();
            match components.next() {
                Some(Component::Normal(first)) if first == "external" => {
                    let Some(Component::Normal(repository)) = components.next() else {
                        return Err(unsupported(3));
                    };
                    let relative = components.as_path();
                    if relative.as_os_str().is_empty() {
                        return Err(unsupported(4));
                    }
                    let since = std::time::Instant::now();
                    self.repository_input(name, repository, relative, input)?;
                    prof::add(prof::REPOSITORY, since);
                }
                Some(Component::Normal(first)) if first == "bazel-out" => {
                    self.generated(name, input, origin)?;
                }
                Some(Component::Normal(first)) => {
                    // A source: the forest must link its top-level entry.
                    if !forest.contains(first) {
                        if fs::symlink_metadata(self.local.x.join(first)).is_err() {
                            return Err(unsupported(5));
                        }
                        forest.insert(first);
                    }
                    match input {
                        Staged::File(file) => {
                            // Reached through a link: it must resolve to
                            // the keyed file (S1); only such sources pay.
                            let direct = self.local.workspace.join(name) == file.path;
                            if direct || self.link_check(name, &file.path, &self.local.x.join(name))
                            {
                                let since = std::time::Instant::now();
                                self.verify_source(name, file)?;
                                prof::add(prof::SOURCE, since);
                            }
                        }
                        Staged::SourceDirectory(_) => {}
                        Staged::Tree(_) | Staged::Symlink(_) => return Err(unsupported(6)),
                    }
                }
                _ => return Err(unsupported(7)),
            }
        }
        // A runfiles tree's empty files (parameter files without content).
        for (name, content) in &spawn.extra.param_files {
            if let Some(runfiles_root) = roots
                .iter()
                .find(|runfiles_root| name.starts_with(runfiles_root) && name != *runfiles_root)
                && content.is_empty()
            {
                let relative = name
                    .strip_prefix(runfiles_root)
                    .expect("below the runfiles root")
                    .to_path_buf();
                runfiles
                    .entry(runfiles_root)
                    .or_default()
                    .push((relative, RunfileEntry::Empty));
            }
        }
        for (runfiles_root, entries) in runfiles {
            prof::extra(prof::X_RUNFILE_ENTRIES, entries.len() as u64);
            self.runfiles_directory(runfiles_root, entries)?;
        }
        let since = std::time::Instant::now();
        self.producer_siblings(inputs);
        prof::add(prof::SIBLINGS, since);
        Ok(())
    }

    /// Every other output of the actions that produced the spawn's
    /// generated inputs, at its exec path (B51): genuine's execution root
    /// holds every output of every action that ran, and a tool may read a
    /// sibling it was not given (rules_kotlin's JdepsMerge reads the
    /// `-kt.jar` beside the jdeps it merges). Undeclared: never keyed or
    /// verified; what this command placed at a path stays; failures only
    /// leave a sibling out.
    fn producer_siblings(&mut self, inputs: &BTreeMap<PathBuf, Staged>) {
        // The entries' paths borrowed from the inputs (`<root>/actions/<key>`
        // is a prefix of each output's path); those this command has not
        // seen yet, taken under one lock.
        let actions = self.root.join("actions");
        let entry_of = |path: &Path| -> Option<PathBuf> {
            let key = path.strip_prefix(&actions).ok()?.components().next()?;
            Some(actions.join(key))
        };
        let mut seen: FxHashSet<&OsStr> = FxHashSet::default();
        let mut entries: Vec<PathBuf> = Vec::new();
        for input in inputs.values() {
            let path = match input {
                Staged::File(file) => &file.path,
                Staged::Tree(tree) => match tree.files.values().next() {
                    Some(file) => &file.path,
                    None => continue,
                },
                Staged::SourceDirectory(_) | Staged::Symlink(_) => continue,
            };
            let Some(key) = path
                .strip_prefix(&actions)
                .ok()
                .and_then(|below| below.components().next())
            else {
                continue;
            };
            if seen.insert(key.as_os_str()) {
                entries.extend(entry_of(path));
            }
        }
        let entries: Vec<PathBuf> = {
            let mut siblings = self
                .state
                .siblings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut entries: Vec<PathBuf> = entries
                .into_iter()
                .filter(|entry| siblings.insert(entry.clone()))
                .collect();
            entries.sort();
            entries
        };
        for entry in entries {
            let Ok(bytes) = read_manifest(&entry.join("manifest.json"), self.root) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
                continue;
            };
            for output in manifest.outputs {
                // A runfiles tree's MANIFEST (its directory is the tree's)
                // and a remote-only file have nothing to place.
                if output.runfiles.is_some() || output.remote.is_some() {
                    continue;
                }
                let Some(name) = unhex(&output.name)
                    .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
                else {
                    continue;
                };
                if !name.starts_with("bazel-out")
                    || !name
                        .components()
                        .all(|component| matches!(component, Component::Normal(_)))
                {
                    continue;
                }
                let published = entry.join("outputs").join(&name);
                prof::extra(prof::X_SIBLINGS, 1);
                let _ = self.sibling(&name, &published);
            }
        }
    }

    /// The published output `published` at X path `name`, unless this
    /// command placed something there: a file as the published inode, a
    /// tree as a real directory of them, a symlink with its text.
    fn sibling(&mut self, name: &Path, published: &Path) -> Result<(), String> {
        let _placing = placing(name);
        if self.state.get(name).is_some()
            || name
                .ancestors()
                .skip(1)
                .any(|ancestor| self.state.get(ancestor).is_some())
        {
            return Ok(());
        }
        let metadata = fs::symlink_metadata(published)
            .map_err(|e| io_error("cannot inspect", published, e))?;
        let target = self.local.x.join(name);
        let current = fs::symlink_metadata(&target).ok();
        if metadata.file_type().is_symlink() {
            let text =
                fs::read_link(published).map_err(|e| io_error("cannot read", published, e))?;
            let same = current.is_some_and(|current| current.file_type().is_symlink())
                && fs::read_link(&target).is_ok_and(|found| found == text);
            if !same {
                real_parents(&self.local.x, name)?;
                let temporary = self.local.temporary("sibling");
                std::os::unix::fs::symlink(&text, &temporary)
                    .map_err(|e| io_error("cannot link", &temporary, e))?;
                replace(&temporary, &target)?;
            }
            self.state.set(name, Placed::Link(text));
        } else if metadata.is_dir() {
            let mut published_entries = BTreeMap::new();
            let mut found = BTreeMap::new();
            let same = current.as_ref().is_some_and(fs::Metadata::is_dir)
                && walk(published, Path::new(""), &mut published_entries)
                && walk(&target, Path::new(""), &mut found)
                && published_entries.len() == found.len()
                && published_entries.iter().all(|(name, metadata)| {
                    found.get(name).is_some_and(|current| {
                        current.file_type() == metadata.file_type()
                            && (!metadata.is_file() || current.ino() == metadata.ino())
                    })
                });
            if !same {
                let temporary = self.local.temporary("sibling");
                let directories = link_tree(published, &temporary)?;
                real_parents(&self.local.x, name)?;
                replace(&temporary, &target)?;
                seal_directories(&target, &directories)?;
            }
            let root = fs::symlink_metadata(&target)
                .map_err(|e| io_error("cannot inspect", &target, e))?;
            self.state.set(
                name,
                Placed::Relinked {
                    source: published.to_path_buf(),
                    placement: PublishedPlacement::Tree {
                        device: root.dev(),
                        inode: root.ino(),
                    },
                },
            );
        } else if metadata.is_file() {
            let same = current.is_some_and(|current| {
                current.dev() == metadata.dev() && current.ino() == metadata.ino()
            });
            if !same {
                real_parents(&self.local.x, name)?;
                let temporary = self.local.temporary("sibling");
                hard_link(published, &temporary)
                    .map_err(|e| io_error("cannot link", &temporary, e))?;
                replace(&temporary, &target)?;
            }
            self.state.set(
                name,
                Placed::Relinked {
                    source: published.to_path_buf(),
                    placement: PublishedPlacement::File {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                },
            );
        }
        Ok(())
    }

    /// A generated input at `name` (below `bazel-out/`).
    fn generated(&mut self, name: &Path, input: &Staged, origin: &Path) -> Result<(), Failure> {
        match input {
            Staged::File(file) => self.artifact(name, file, origin),
            Staged::Tree(tree) => self.tree(name, tree, origin),
            Staged::Symlink(text) => self.link(name, text),
            Staged::SourceDirectory(directory) => {
                let target = directory.root.clone();
                self.link(name, &target)
            }
        }
    }

    /// The artifact published at `origin` (resolved to `file`) at its X
    /// path `name`: the file itself, or for an `actions.symlink` alias a
    /// link to what it names (its X path when that is generated, as
    /// genuine's SymlinkAction links the target's execution root path).
    fn artifact(&mut self, name: &Path, file: &Input, origin: &Path) -> Result<(), Failure> {
        let since = std::time::Instant::now();
        materialize(self.cas, self.root, &file.path)?;
        prof::add(prof::MATERIALIZE, since);
        if file.path == origin {
            if repository_tree_file(self.root, &file.path) || live_source(self.root, file) {
                // Not a published output (never expected below bazel-out).
                return Err(unsupported(8));
            }
            return self.file(name, file);
        }
        // An alias: published symlinks resolved to `file`.
        if let Some(exec) = self.exec_path(&file.path) {
            self.file(&exec, file)?;
            let target = self.local.x.join(&exec);
            return self.link(name, &target);
        }
        let target = file.path.clone();
        self.verify_outside(name, file)?;
        self.link(name, &target)
    }

    /// The exec path of a published output (`<root>/actions/<key>/outputs/
    /// <exec path>`), only below `bazel-out/`.
    fn exec_path(&self, path: &Path) -> Option<PathBuf> {
        let entry = action_entry(self.root, path)?;
        let exec = path.strip_prefix(entry.join("outputs")).ok()?;
        (exec.starts_with("bazel-out")
            && exec
                .components()
                .all(|component| matches!(component, Component::Normal(_))))
        .then(|| exec.to_path_buf())
    }

    /// A store file of `file`'s content at X path `name`: the blob for the
    /// first artifact of its content this command placed, the `n`th
    /// distinct copy for the `n`th further one.
    fn file(&mut self, name: &Path, file: &Input) -> Result<(), Failure> {
        let since = std::time::Instant::now();
        let _placing = placing(name);
        if let Some(Placed::File {
            artifact,
            store,
            device,
            state,
        }) = self.state.get(name)
            && artifact == file.path
            && still_file(&self.local.x.join(name), device, state)
        {
            self.staged.push(blob_staged(name, store, state));
            prof::add(prof::FILE_HIT, since);
            return Ok(());
        }
        let result = self.file_slow(name, file);
        prof::add(prof::FILE_SLOW, since);
        result
    }

    fn file_slow(&mut self, name: &Path, file: &Input) -> Result<(), Failure> {
        let ordinal = self.state.ordinal(file);
        let (cas, root) = (self.cas, self.root);
        let ensure = || match ordinal {
            0 => ensure_blob(cas, file, root),
            ordinal => ensure_copy(cas, file, root, ordinal),
        };
        let store = ensure()?;
        let target = self.local.x.join(name);
        let current = fs::symlink_metadata(&target).ok();
        let stored = store_metadata(&store).ok();
        let (store, metadata) = match (current, stored) {
            (Some(current), Some(stored))
                if current.is_file()
                    && current.dev() == stored.dev()
                    && current.ino() == stored.ino() =>
            {
                count(KEPT);
                (store, current)
            }
            _ => {
                real_parents(&self.local.x, name)?;
                let temporary = self.local.temporary("input");
                let store = link_ensured(ensure, &temporary, blob_mode(file))?;
                replace(&temporary, &target)?;
                count(FILES);
                let metadata = fs::symlink_metadata(&target)
                    .map_err(|e| io_error("cannot inspect", &target, e))?;
                (store, metadata)
            }
        };
        let state = inode_state(&metadata);
        self.state.set(
            name,
            Placed::File {
                artifact: file.path.clone(),
                store: store.clone(),
                device: metadata.dev(),
                state,
            },
        );
        self.staged.push(blob_staged(name, store, state));
        Ok(())
    }

    /// A symlink with `text` at X path `name`.
    fn link(&mut self, name: &Path, text: &Path) -> Result<(), Failure> {
        let since = std::time::Instant::now();
        let result = self.link_untimed(name, text);
        prof::add(prof::LINK, since);
        result
    }

    fn link_untimed(&mut self, name: &Path, text: &Path) -> Result<(), Failure> {
        let _placing = placing(name);
        let target = self.local.x.join(name);
        if matches!(self.state.get(name), Some(Placed::Link(placed)) if placed == text)
            && still_link(&target, text)
        {
            return Ok(());
        }
        let current = fs::symlink_metadata(&target)
            .ok()
            .filter(|metadata| metadata.file_type().is_symlink())
            .and_then(|_| fs::read_link(&target).ok());
        if current.as_deref() != Some(text) {
            real_parents(&self.local.x, name)?;
            let temporary = self.local.temporary("link");
            std::os::unix::fs::symlink(text, &temporary)
                .map_err(|e| io_error("cannot link", &temporary, e))?;
            replace(&temporary, &target)?;
            count(LINKS);
        }
        self.state.set(name, Placed::Link(text.to_path_buf()));
        Ok(())
    }

    /// The placed tree at X path `name`, checked after the process.
    fn stage_tree(&mut self, name: &Path, placed: Arc<PlacedTree>) {
        self.staged_trees
            .insert(name.to_path_buf(), self.trees.len());
        self.trees.push(StagedTree {
            name: name.to_path_buf(),
            placed,
            position: self.staged.len(),
        });
    }

    /// The tree artifact published at `origin` at X path `name`: a real
    /// directory (its directories read-only, like the published tree) of
    /// its files' store inodes.
    fn tree(&mut self, name: &Path, tree: &Tree, origin: &Path) -> Result<(), Failure> {
        if self
            .staged_trees
            .get(name)
            .is_some_and(|at| self.trees[*at].placed.source == origin)
        {
            return Ok(());
        }
        let since = std::time::Instant::now();
        let _placing = placing(name);
        prof::add(prof::TREE_LOCK, since);
        // Taken again while X still shows the placement's every directory
        // (review S2: an entry added, removed, renamed or replaced anywhere
        // in it moves its directory's modification and change time, a
        // directory replaced its inode). Its files are checked after the process,
        // each against its state at placement ([`check_staging`]), which a
        // change in place (`chmod` and a write: no directory moves) cannot
        // keep: a spawn never succeeds on a tree file that changed since it
        // was placed.
        if let Some(Placed::Tree(placed)) = self.state.get(name)
            && placed.source == origin
            && {
                let check = std::time::Instant::now();
                let settled = placed.settled.load(Ordering::Acquire);
                let still = placed.still_in_place(&self.local.x.join(name));
                prof::add(
                    if settled {
                        prof::TREE_CHECK_SETTLED
                    } else {
                        prof::TREE_CHECK_UNSETTLED
                    },
                    check,
                );
                still
            }
        {
            prof::extra(prof::X_TREE_HIT_FILES, placed.files.len() as u64);
            self.stage_tree(name, placed);
            prof::add(prof::TREE_HIT, since);
            return Ok(());
        }
        prof::add(prof::TREE_MISS_CHECK, since);
        prof::extra(prof::X_TREE_SLOW_FILES, tree.files.len() as u64);
        if let Some((relative, input)) = tree.files.iter().next()
            && strip_suffix(&input.path, relative) != Some(origin)
        {
            prof::extra(prof::X_ALIAS_TREES, 1);
            prof::extra(prof::X_ALIAS_TREE_FILES, tree.files.len() as u64);
        }
        let since = std::time::Instant::now();
        // The store file of every tree file.
        let mut wanted: Vec<WantedTreeFile> = Vec::with_capacity(tree.files.len());
        for (file, input) in &tree.files {
            let ordinal = self.state.ordinal(input);
            let ensure = std::time::Instant::now();
            let store = match ordinal {
                0 => ensure_blob(self.cas, input, self.root)?,
                ordinal => ensure_copy(self.cas, input, self.root, ordinal)?,
            };
            prof::add(
                if ordinal == 0 {
                    prof::ENSURE_BLOB
                } else {
                    prof::ENSURE_COPY
                },
                ensure,
            );
            let metadata =
                store_metadata(&store).map_err(|e| io_error("cannot inspect", &store, e))?;
            wanted.push(WantedTreeFile {
                relative: file,
                input,
                ordinal: u32::try_from(ordinal).unwrap_or(u32::MAX),
                store,
                metadata,
            });
        }
        prof::add(prof::TREE_ENSURE, since);
        let since = std::time::Instant::now();
        let target = self.local.x.join(name);
        let kept = fs::symlink_metadata(&target)
            .ok()
            .filter(|metadata| metadata.file_type().is_dir())
            .is_some_and(|_| tree_holds(&target, tree, &wanted));
        prof::add(prof::TREE_HOLDS, since);
        let since = std::time::Instant::now();
        if kept {
            count(KEPT);
        } else {
            let temporary = self.local.temporary("tree");
            fs::create_dir(&temporary).map_err(|e| io_error("cannot create", &temporary, e))?;
            for directory in &tree.directories {
                fs::create_dir_all(temporary.join(directory))
                    .map_err(|e| io_error("cannot create", &temporary.join(directory), e))?;
            }
            for file in &wanted {
                let path = temporary.join(file.relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_error("cannot create", parent, e))?;
                }
                link_or_copy(&file.store, &path, blob_mode(file.input))?;
            }
            real_parents(&self.local.x, name)?;
            replace(&temporary, &target)?;
            // Sealed in place: moving a directory to another parent needs
            // its own write permission.
            seal_directories(&target, &tree.directories)?;
            count(TREES);
        }
        prof::add(prof::TREE_BUILD, since);
        let since = std::time::Instant::now();
        let placed = Arc::new(PlacedTree::record(
            &target,
            origin,
            self.cas,
            &tree.directories,
            &wanted,
        )?);
        self.state.set(name, Placed::Tree(Arc::clone(&placed)));
        self.stage_tree(name, placed);
        prof::add(prof::TREE_RECORD, since);
        Ok(())
    }

    /// A tool's runfile: where its link points, once what it names is
    /// placed (genuine's runfiles tree links a generated file to its
    /// execution root path, a source to the workspace, a repository's file
    /// into the repository).
    fn runfile(
        &mut self,
        name: &Path,
        runfiles_root: &Path,
        input: &Staged,
        origin: &Path,
    ) -> Result<RunfileEntry, Failure> {
        match input {
            Staged::File(file) => {
                if let Some(exec) = self.exec_path(origin) {
                    self.artifact(&exec, file, origin)?;
                    return Ok(RunfileEntry::Link(self.local.x.join(exec)));
                }
                if !repository_tree_file(self.root, origin) && origin.starts_with(self.root) {
                    return Err(unsupported(9));
                }
                let since = std::time::Instant::now();
                let result = self.runfile_outside(name, runfiles_root, file, origin);
                prof::add(prof::RUNFILE_OUTSIDE, since);
                result
            }
            Staged::Tree(tree) => {
                let exec = self.exec_path(origin).ok_or_else(|| unsupported(10))?;
                self.tree(&exec, tree, origin)?;
                Ok(RunfileEntry::Link(self.local.x.join(exec)))
            }
            Staged::Symlink(text) => Ok(RunfileEntry::Link(text.clone())),
            Staged::SourceDirectory(directory) => Ok(RunfileEntry::Link(directory.root.clone())),
        }
    }

    /// [`Placer::runfile`] of a file outside the action cache.
    fn runfile_outside(
        &mut self,
        name: &Path,
        runfiles_root: &Path,
        file: &Input,
        origin: &Path,
    ) -> Result<RunfileEntry, Failure> {
        self.verify_outside(name, file)?;
        // The file at its runfiles path in its repository (the
        // workspace for `_main`), as genuine's runfiles tree names
        // it — a link of the repository stays a link — when that
        // is the file the key read.
        let below = name.strip_prefix(runfiles_root).unwrap_or(name);
        let mut components = below.components();
        if let (Some(Component::Normal(repository)), relative) =
            (components.next(), components.as_path())
            && !relative.as_os_str().is_empty()
        {
            let directory = if repository == "_main" {
                Some(self.local.workspace.clone())
            } else {
                self.repositories.get(repository).cloned()
            };
            if let Some(directory) = directory {
                let named = directory.join(relative);
                // The keyed file itself needs no resolving (P11: two
                // `canonicalize` per runfile and spawn otherwise).
                if named == file.path {
                    return Ok(RunfileEntry::Link(named));
                }
                if fs::canonicalize(&named)
                    .is_ok_and(|resolved| Some(resolved) == fs::canonicalize(&file.path).ok())
                {
                    self.link_check(name, &file.path, &named);
                    return Ok(RunfileEntry::Link(named));
                }
            }
        }
        if origin != file.path {
            self.link_check(name, &file.path, origin);
        }
        Ok(RunfileEntry::Link(origin.to_path_buf()))
    }

    /// The runfiles directory `runfiles_root` (a real directory of
    /// symlinks and empty files, its own directories real), placed by
    /// difference: kept when it holds exactly these entries.
    fn runfiles_directory(
        &mut self,
        runfiles_root: &Path,
        entries: Vec<(PathBuf, RunfileEntry)>,
    ) -> Result<(), Failure> {
        let since = std::time::Instant::now();
        let _placing = placing(runfiles_root);
        let target = self.local.x.join(runfiles_root);
        if let Some(Placed::Runfiles {
            device,
            directories,
            ..
        }) = self.state.get(runfiles_root)
            && still_directories(&target, device, &directories)
        {
            prof::add(prof::RUNFILES_DIR_HIT, since);
            return Ok(());
        }
        let result = self.runfiles_directory_slow(runfiles_root, &target, entries);
        prof::add(prof::RUNFILES_DIR_SLOW, since);
        result
    }

    fn runfiles_directory_slow(
        &mut self,
        runfiles_root: &Path,
        target: &Path,
        entries: Vec<(PathBuf, RunfileEntry)>,
    ) -> Result<(), Failure> {
        let target = target.to_path_buf();
        let kept = fs::symlink_metadata(&target)
            .ok()
            .filter(|metadata| metadata.file_type().is_dir())
            .is_some_and(|_| runfiles_hold(&target, &entries));
        if kept {
            count(KEPT);
        } else {
            let temporary = self.local.temporary("runfiles");
            fs::create_dir(&temporary).map_err(|e| io_error("cannot create", &temporary, e))?;
            for (relative, entry) in &entries {
                let path = temporary.join(relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_error("cannot create", parent, e))?;
                }
                match entry {
                    RunfileEntry::Link(text) => std::os::unix::fs::symlink(text, &path)
                        .map_err(|e| io_error("cannot link", &path, e))?,
                    RunfileEntry::Empty => {
                        File::create(&path).map_err(|e| io_error("cannot create", &path, e))?;
                    }
                }
            }
            real_parents(&self.local.x, runfiles_root)?;
            replace(&temporary, &target)?;
            count(RUNFILES);
        }
        let metadata =
            fs::symlink_metadata(&target).map_err(|e| io_error("cannot inspect", &target, e))?;
        let subdirectories = runfiles_directories(&entries);
        let directories = directory_identities(
            &target,
            std::iter::once(Path::new("")).chain(subdirectories.iter().copied()),
        )?;
        self.state.set(
            runfiles_root,
            Placed::Runfiles {
                device: metadata.dev(),
                inode: metadata.ino(),
                directories,
            },
        );
        Ok(())
    }

    /// An input below `external/<repository>/`: the repository's link, and
    /// the file verified where X presents it.
    fn repository_input(
        &mut self,
        name: &Path,
        repository: &OsStr,
        relative: &Path,
        input: &Staged,
    ) -> Result<(), Failure> {
        let directory = match input {
            Staged::File(_) => self.repository_directory(repository)?,
            Staged::SourceDirectory(directory) => strip_suffix(&directory.root, relative)
                .ok_or_else(|| unsupported(11))?
                .to_path_buf(),
            Staged::Tree(_) | Staged::Symlink(_) => return Err(unsupported(12)),
        };
        // The repository's link is checked (and placed) once per spawn,
        // not for each of its files the spawn reads.
        let placed = match self.externals.get(repository) {
            Some(placed) => placed.clone(),
            None => {
                let link = Path::new("external").join(repository);
                let placed = self.external(&link, &directory)?;
                self.externals
                    .insert(repository.to_os_string(), placed.clone());
                placed
            }
        };
        let Staged::File(file) = input else {
            return Ok(());
        };
        if placed != directory || strip_suffix(&file.path, relative) != Some(directory.as_path()) {
            // Not the file at its own path in the directory X links (a link
            // of the repository leads to it, or another input named
            // another directory): what X presents must be the keyed file.
            return self.verify_in_place(name, &placed.join(relative), file);
        }
        if repository_tree_file(self.root, &file.path) {
            self.staged
                .push(tree_link_state(file, name).map_err(Failure::Error)?);
            Ok(())
        } else if live_source(self.root, file) {
            self.verify_source(name, file)
        } else {
            self.verify_in_place(name, &directory.join(relative), file)
        }
    }

    /// The directory of `repository` this command's input `file` (at
    /// `relative` in it, named by `origin`) comes from: the published tree
    /// (or local directory) it resolved into, the mutable slot it names,
    /// or for the embedded tools (a compiled-in input such as genrule's
    /// setup script) their tree.
    fn repository_directory(&self, repository: &OsStr) -> Result<PathBuf, Failure> {
        if let Some(directory) = self.repositories.get(repository) {
            return Ok(directory.clone());
        }
        if repository == "bazel_tools" {
            let builtins = self.root.join("repositories").join("builtins");
            return crate::builtin_tools::probe_existing(&builtins)
                .or_else(|_| crate::builtin_tools::materialize(&builtins))
                .map_err(Failure::Error);
        }
        Err(unsupported(13))
    }

    /// `X/external/<repository>` linking `directory` (genuine plants the
    /// link when a package of the repository is needed and creates
    /// `external/` with the first one, SymlinkForest
    /// .plantSingleSymlinkForExternalRepo); the directory it links when
    /// this command placed another one first.
    fn external(&mut self, link: &Path, directory: &Path) -> Result<PathBuf, Failure> {
        let _placing = placing(link);
        let target = self.local.x.join(link);
        if let Some(Placed::Link(placed)) = self.state.get(link)
            && still_link(&target, &placed)
        {
            return Ok(placed);
        }
        let current = fs::symlink_metadata(&target)
            .ok()
            .filter(|metadata| metadata.file_type().is_symlink())
            .and_then(|_| fs::read_link(&target).ok());
        if current.as_deref() != Some(directory) {
            real_parents(&self.local.x, link)?;
            let temporary = self.local.temporary("external");
            std::os::unix::fs::symlink(directory, &temporary)
                .map_err(|e| io_error("cannot link", &temporary, e))?;
            replace(&temporary, &target)?;
            count(LINKS);
        }
        self.state.set(link, Placed::Link(directory.to_path_buf()));
        Ok(directory.to_path_buf())
    }

    /// A file outside the cache (a source, a local repository's file) or
    /// in a repository tree, which X presents through a link.
    fn verify_outside(&mut self, name: &Path, file: &Input) -> Result<(), Failure> {
        if repository_tree_file(self.root, &file.path) {
            self.staged
                .push(tree_link_state(file, name).map_err(Failure::Error)?);
            Ok(())
        } else if live_source(self.root, file) {
            self.verify_source(name, file)
        } else {
            Err(unsupported(14))
        }
    }

    /// A source X presents through the forest: verified like a live source
    /// link ([`stage_live_link`]) without the link, checked after the
    /// process ([`check_staged`]); one modified in the last 2 s (or on a
    /// filesystem stamped by another host's clock) is hashed again then.
    /// A source that is no longer the keyed file runs anyway, as in
    /// genuine, but its result is not persisted ([`Placer::concurrent`]).
    fn verify_source(&mut self, name: &Path, file: &Input) -> Result<(), Failure> {
        let start = SystemTime::now();
        let Ok((metadata, directory)) = tree_file_metadata(&file.path) else {
            self.note_concurrent(name);
            return Ok(());
        };
        if !metadata.is_file()
            || metadata.size() != file.size
            || metadata.permissions().mode() & 0o7777 != file.mode
        {
            self.note_concurrent(name);
            return Ok(());
        }
        let settled = modified_before_margin(&metadata, start)
            && local_clock_device(metadata.dev(), &file.path);
        let Ok((digest, metadata)) = hash_linked_file(&file.path, metadata) else {
            self.note_concurrent(name);
            return Ok(());
        };
        if digest != file.digest {
            self.note_concurrent(name);
            return Ok(());
        }
        self.live.push(StagedFile {
            destination: name.to_path_buf(),
            blob: file.path.clone(),
            state: inode_state(&metadata),
            tree_link: Some(file.digest),
            // An unsettled source is hashed again after the process (no
            // change time matches this one).
            ctime: if settled {
                (metadata.ctime(), metadata.ctime_nsec())
            } else {
                UNSETTLED
            },
            tree_directory: directory,
            live: true,
        });
        Ok(())
    }

    /// An input X presents as `path` (a file of a linked repository
    /// directory that is not where the key read it, e.g. the embedded
    /// tools' copy of a compiled-in input): it must hold the keyed content
    /// and executable bits now, and is checked like a tree link after the
    /// process.
    fn verify_in_place(&mut self, name: &Path, path: &Path, file: &Input) -> Result<(), Failure> {
        // Outside the cache (a local repository's directory, live like a
        // source): a change only keeps the result from being persisted,
        // and the path must still resolve to that file after the process.
        let live = !path.starts_with(self.root);
        let changed = |placer: &mut Self| {
            if live {
                placer.note_concurrent(name);
                Ok(())
            } else {
                Err(Failure::Error(format!(
                    "input '{}' changed while it was being staged",
                    path.display()
                )))
            }
        };
        let Ok(resolved) = fs::canonicalize(path) else {
            return changed(self);
        };
        let Ok(metadata) = fs::symlink_metadata(&resolved) else {
            return changed(self);
        };
        if !metadata.is_file()
            || metadata.size() != file.size
            || metadata.permissions().mode() & 0o111 != file.executable
        {
            return changed(self);
        }
        let Ok((digest, metadata)) = hash_linked_file(&resolved, metadata) else {
            return changed(self);
        };
        if digest != file.digest {
            return changed(self);
        }
        let staged = StagedFile {
            destination: name.to_path_buf(),
            blob: resolved.clone(),
            state: inode_state(&metadata),
            tree_link: Some(file.digest),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
            tree_directory: None,
            live,
        };
        if live {
            self.links.push((name.to_path_buf(), resolved));
            self.live.push(staged);
        } else {
            self.staged.push(staged);
        }
        Ok(())
    }

    /// The input at X path `name` was not the keyed file when it was
    /// placed (or `name` no longer resolves to it): the spawn runs with
    /// what is there, like genuine's, and its result is used by this
    /// command but never persisted (the cache, the disk and remote caches;
    /// `--guard_against_concurrent_changes=lite`).
    fn note_concurrent(&mut self, name: &Path) {
        self.concurrent.get_or_insert_with(|| name.to_path_buf());
    }

    /// A source X reaches at `name` through a link (of the workspace or a
    /// repository: `src/link -> real.txt`, `third_party -> vendor/v1`)
    /// must resolve to `file`, the file the key read, now and after the
    /// process; a link pointed elsewhere since the key is a concurrent
    /// change ([`Placer::note_concurrent`]). Whether it still did.
    fn link_check(&mut self, name: &Path, file: &Path, at: &Path) -> bool {
        let since = std::time::Instant::now();
        let expected = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let result = if fs::canonicalize(at).is_ok_and(|found| found == expected) {
            self.links.push((name.to_path_buf(), expected));
            true
        } else {
            self.note_concurrent(name);
            false
        };
        prof::add(prof::LINK_CHECK, since);
        result
    }
}

/// Whether X path `target` is still the regular file this command placed
/// (device and inode, and the state it was placed in): a spawn may replace
/// its own input in X (`sed -i`, `mv` over it), and a later spawn of the
/// command must not take the replacement for the placed file.
fn still_file(target: &Path, device: u64, state: InodeState) -> bool {
    fs::symlink_metadata(target).is_ok_and(|current| {
        current.is_file() && current.dev() == device && inode_state(&current) == state
    })
}

/// The identity of each directory `relatives` names below the placed
/// directory `target` ([`Directories`]).
fn directory_identities<'p>(
    target: &Path,
    relatives: impl Iterator<Item = &'p Path>,
) -> Result<Directories, Failure> {
    let mut directories = Vec::new();
    for relative in relatives {
        let path = target.join(relative);
        let metadata =
            fs::symlink_metadata(&path).map_err(|e| io_error("cannot inspect", &path, e))?;
        directories.push((
            relative.to_path_buf(),
            metadata.ino(),
            (metadata.mtime(), metadata.mtime_nsec()),
        ));
    }
    Ok(Arc::new(directories))
}

/// Whether every directory of the placement at X path `target` is still
/// the real directory this command placed (device, inode, modification
/// time: an entry added, removed or renamed in it moves the latter).
fn still_directories(
    target: &Path,
    device: u64,
    directories: &[(PathBuf, u64, (i64, i64))],
) -> bool {
    directories.iter().all(|(relative, inode, mtime)| {
        fs::symlink_metadata(target.join(relative)).is_ok_and(|current| {
            current.is_dir()
                && current.dev() == device
                && current.ino() == *inode
                && (current.mtime(), current.mtime_nsec()) == *mtime
        })
    })
}

/// Whether X path `target` is still a symlink with `text`.
fn still_link(target: &Path, text: &Path) -> bool {
    fs::symlink_metadata(target).is_ok_and(|current| current.file_type().is_symlink())
        && fs::read_link(target).is_ok_and(|found| found == text)
}

/// A change time no file shows: a live source staged with it is hashed
/// again after the process ([`check_staged`]).
const UNSETTLED: (i64, i64) = (i64::MIN, -1);

fn blob_staged(name: &Path, store: PathBuf, state: InodeState) -> StagedFile {
    StagedFile {
        destination: name.to_path_buf(),
        blob: store,
        state,
        tree_link: None,
        ctime: (0, 0),
        tree_directory: None,
        live: false,
    }
}

/// `path` without its trailing components `suffix`.
fn strip_suffix<'a>(path: &'a Path, suffix: &Path) -> Option<&'a Path> {
    let mut path = path;
    for component in suffix.components().rev() {
        if path.file_name() != Some(component.as_os_str()) {
            return None;
        }
        path = path.parent()?;
    }
    Some(path)
}

/// Whether the real directory `directory` holds exactly the tree: its
/// directories and its files as the wanted store inodes.
fn tree_holds(directory: &Path, tree: &Tree, wanted: &[WantedTreeFile]) -> bool {
    let mut found: BTreeMap<PathBuf, fs::Metadata> = BTreeMap::new();
    if !walk(directory, Path::new(""), &mut found) {
        return false;
    }
    found.len() == tree.directories.len() + wanted.len()
        && tree
            .directories
            .iter()
            .all(|name| found.get(name).is_some_and(fs::Metadata::is_dir))
        && wanted.iter().all(|file| {
            found.get(file.relative).is_some_and(|metadata| {
                metadata.is_file()
                    && metadata.dev() == file.metadata.dev()
                    && metadata.ino() == file.metadata.ino()
            })
        })
}

/// The directories of a runfiles directory holding `entries` (below it:
/// every entry's ancestors but itself).
fn runfiles_directories(entries: &[(PathBuf, RunfileEntry)]) -> BTreeSet<&Path> {
    let mut directories: BTreeSet<&Path> = BTreeSet::new();
    for (name, _) in entries {
        for ancestor in name.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() || !directories.insert(ancestor) {
                break;
            }
        }
    }
    directories
}

/// Whether the real directory `directory` holds exactly `entries` (links
/// with their texts, empty files) and the directories above them.
fn runfiles_hold(directory: &Path, entries: &[(PathBuf, RunfileEntry)]) -> bool {
    let mut found: BTreeMap<PathBuf, fs::Metadata> = BTreeMap::new();
    if !walk(directory, Path::new(""), &mut found) {
        return false;
    }
    let directories = runfiles_directories(entries);
    found.len() == entries.len() + directories.len()
        && directories
            .iter()
            .all(|name| found.get(*name).is_some_and(fs::Metadata::is_dir))
        && entries.iter().all(|(name, entry)| {
            found.get(name).is_some_and(|metadata| match entry {
                RunfileEntry::Link(text) => {
                    metadata.file_type().is_symlink()
                        && fs::read_link(directory.join(name)).is_ok_and(|found| found == *text)
                }
                RunfileEntry::Empty => metadata.is_file() && metadata.len() == 0,
            })
        })
}

/// Every entry below `directory` (relative to the walk's start), never
/// following a link; false when a directory cannot be read.
fn walk(directory: &Path, relative: &Path, found: &mut BTreeMap<PathBuf, fs::Metadata>) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(metadata) = entry.metadata() else {
            return false;
        };
        let name = relative.join(entry.file_name());
        if metadata.is_dir() && !walk(&entry.path(), &name, found) {
            return false;
        }
        found.insert(name, metadata);
    }
    true
}

/// Make the tree's directories read-only like the published tree's,
/// deepest first, then its root.
fn seal_directories(root: &Path, directories: &BTreeSet<PathBuf>) -> Result<(), String> {
    let mut directories: Vec<&PathBuf> = directories.iter().collect();
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        set_mode(&root.join(directory), OUTPUT_MODE)?;
    }
    set_mode(root, TREE_ROOT_MODE)
}

/// Make every ancestor of X path `name` below X a real directory: a
/// symlink an earlier output tree left (a tree artifact or runfiles
/// directory linking into the action cache) or a file is replaced, so
/// nothing is ever written through a link
/// (ActionOutputDirectoryHelper.forceCreateDirectoryAndParents).
fn real_parents(x: &Path, name: &Path) -> Result<(), String> {
    let Some(parent) = name.parent() else {
        return Ok(());
    };
    let mut path = x.to_path_buf();
    for component in parent.components() {
        path.push(component);
        let known = REAL_DIRECTORIES.with(|known| {
            known
                .borrow()
                .as_ref()
                .is_some_and(|known| known.contains(&path))
        });
        if known {
            continue;
        }
        real_directory(&path)?;
        REAL_DIRECTORIES.with(|known| {
            if let Some(known) = known.borrow_mut().as_mut() {
                known.insert(path.clone());
            }
        });
    }
    Ok(())
}

thread_local! {
    /// The directories [`real_parents`] found (or made) real during one
    /// placement, preparation or relinking of a spawn on this thread
    /// ([`RealDirectories`]).
    static REAL_DIRECTORIES: std::cell::RefCell<Option<FxHashSet<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// While alive, [`real_parents`] on this thread checks each directory once
/// (P11: every output's every ancestor was inspected for each output of a
/// spawn): what one spawn's placement writes into X never turns its own
/// directories into links again, so the check of a later path in the same
/// directory would find it again.
struct RealDirectories;

impl RealDirectories {
    fn enter() -> Self {
        REAL_DIRECTORIES.with(|known| *known.borrow_mut() = Some(FxHashSet::default()));
        RealDirectories
    }
}

impl Drop for RealDirectories {
    fn drop(&mut self) {
        REAL_DIRECTORIES.with(|known| *known.borrow_mut() = None);
    }
}

fn real_directory(path: &Path) -> Result<(), String> {
    for _ in 0..3 {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) if fs::symlink_metadata(path).is_ok_and(|now| now.is_dir()) => {
                    return Ok(());
                }
                Err(error) => return Err(io_error("cannot replace", path, error)),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("cannot inspect", path, error)),
        }
        match fs::create_dir(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error("cannot create directory", path, error)),
        }
    }
    Err(format!(
        "cannot create directory '{}': replaced concurrently",
        path.display()
    ))
}

/// Give the real directory `path` (lstat `metadata`) its owner's
/// permissions: a read-only tree directory cannot move to another parent.
fn owner_writable(path: &Path, metadata: &fs::Metadata) {
    let mode = metadata.permissions().mode();
    if metadata.is_dir() && mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    }
}

/// The standalone spawns in X running now and the placements retired by a
/// re-placement, on one clock: a generation counter (P11 NIT). A retired
/// placement can only be in use — as a working directory, an open
/// directory, a walk in progress — by a spawn that started before it was
/// retired (any lookup after the swap finds the new one), and only while
/// that spawn runs ([`RunningSpawn`]).
struct Generations {
    next: u64,
    /// The start generations of the spawns running now.
    running: BTreeSet<u64>,
    /// Per X path: its retired placements still kept (retired generation,
    /// where it is now).
    leftovers: BTreeMap<PathBuf, Vec<(u64, PathBuf)>>,
}

static GENERATIONS: Mutex<Generations> = Mutex::new(Generations {
    next: 0,
    running: BTreeSet::new(),
    leftovers: BTreeMap::new(),
});

fn generations() -> std::sync::MutexGuard<'static, Generations> {
    GENERATIONS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Generations {
    /// A spawn starts: its generation.
    fn start(&mut self) -> u64 {
        let start = self.next;
        self.next += 1;
        self.running.insert(start);
        start
    }

    /// The placement at `target` was swapped out to `leftover`: kept; the
    /// earlier leftovers of `target` no running spawn can be in — every
    /// spawn running now started after they were retired — returned to be
    /// removed.
    fn retire(&mut self, target: &Path, leftover: PathBuf) -> Vec<PathBuf> {
        let retired = self.next;
        self.next += 1;
        let oldest = self.running.first().copied();
        let kept = self.leftovers.entry(target.to_path_buf()).or_default();
        let (gone, still): (Vec<_>, Vec<_>) = kept
            .drain(..)
            .partition(|(at, _)| oldest.is_none_or(|oldest| oldest > *at));
        *kept = still;
        kept.push((retired, leftover));
        gone.into_iter().map(|(_, path)| path).collect()
    }
}

/// A standalone spawn in X, from before its inputs are placed until its
/// staging is dropped (after its process, the check after it and the
/// relinking of its outputs).
pub(super) struct RunningSpawn(u64);

impl RunningSpawn {
    pub(super) fn enter() -> Self {
        RunningSpawn(generations().start())
    }
}

impl Drop for RunningSpawn {
    fn drop(&mut self) {
        generations().running.remove(&self.0);
    }
}

/// The placement at `target` was just swapped out to `leftover`: kept, and
/// the earlier leftovers of `target` that no running spawn can still be in
/// — every spawn running now started after they were retired — removed.
/// So a tool that dirties its own runfiles directory on every run (Python's
/// `__pycache__`) leaves at most the placements that spawns still running
/// may use, plus the newest, instead of one per run until the end of the
/// command.
fn retire(target: &Path, leftover: PathBuf) {
    let gone = generations().retire(target, leftover);
    for path in gone {
        let _ = crate::output_base::remove_tree(&path);
    }
}

/// Forget the leftovers of the last command (its temporaries are gone).
fn forget_leftovers() {
    generations().leftovers.clear();
}

/// Rename `temporary` over `target`; a directory at `target` is swapped
/// out (never followed) and kept while a spawn may use it ([`retire`]).
fn replace(temporary: &Path, target: &Path) -> Result<(), String> {
    let renamed = match fs::rename(temporary, target) {
        Ok(()) => Ok(()),
        Err(error) => match fs::symlink_metadata(target) {
            Ok(metadata) if metadata.is_dir() => {
                owner_writable(target, &metadata);
                // Swapped in one step (renameat2 RENAME_EXCHANGE, macOS
                // RENAME_SWAP): a spawn reading the directory meanwhile finds
                // the old placement or the new one, never neither (a tool's
                // runfiles directory a Python spawn wrote `__pycache__` into
                // is placed again by the next spawn while others still read
                // it). Moved aside first where the filesystem cannot swap.
                // The old placement stays where `temporary` was, in this
                // process's temporaries (`.tmp-<pid>`, removed with them at
                // the end of the execution phase, crate::execroot::finish,
                // or swept by the next command): a spawn whose working
                // directory or open directory is in it (`cd "$RUNFILES"`, a
                // walk) keeps its entries to the end (review SHOULD-FIX 2)
                // — until no spawn that started before it was retired runs
                // any more ([`retire`]). Its files are links of store files,
                // which the collection keeps while they have other links (it
                // removes a blob of one link only).
                match rustix::fs::renameat_with(
                    rustix::fs::CWD,
                    temporary,
                    rustix::fs::CWD,
                    target,
                    rustix::fs::RenameFlags::EXCHANGE,
                ) {
                    Ok(()) => {
                        retire(target, temporary.to_path_buf());
                        Ok(())
                    }
                    Err(_) => {
                        let aside = temporary.with_extension("old");
                        fs::rename(target, &aside)
                            .and_then(|()| fs::rename(temporary, target))
                            .inspect(|()| retire(target, aside))
                    }
                }
            }
            // A directory cannot replace a file or a link (an earlier output
            // tree's link of a tree or runfiles directory): it goes first.
            Ok(_) if fs::symlink_metadata(temporary).is_ok_and(|metadata| metadata.is_dir()) => {
                fs::remove_file(target).and_then(|()| fs::rename(temporary, target))
            }
            _ => Err(error),
        },
    };
    renamed.map_err(|error| {
        let _ = crate::output_base::remove_tree(temporary);
        io_error("cannot place", target, error)
    })
}

/// After a standalone spawn (and every process it left): the first live
/// input that was not the keyed file when placed, no longer resolves to it
/// through its links, or changed while the spawn ran; `None` when every
/// one is unchanged. Such a result is used but never persisted.
pub(super) fn concurrent_change(x: &Path, staging: &Staging) -> Option<PathBuf> {
    let since = std::time::Instant::now();
    let result = concurrent_change_untimed(x, staging);
    prof::add(prof::AFTER_CONCURRENT, since);
    result
}

fn concurrent_change_untimed(x: &Path, staging: &Staging) -> Option<PathBuf> {
    if let Some(name) = &staging.concurrent {
        return Some(name.clone());
    }
    for (name, expected) in &staging.links {
        if !fs::canonicalize(x.join(name)).is_ok_and(|found| found == *expected) {
            return Some(name.clone());
        }
    }
    if check_staged(&staging.live, x).is_ok() {
        return None;
    }
    staging
        .live
        .iter()
        .find(|file| check_staged(std::slice::from_ref(*file), x).is_err())
        .or(staging.live.first())
        .map(|file| file.destination.clone())
}

/// Before the spawn (AbstractAction.deleteOutputs,
/// ActionOutputDirectoryHelper): every declared output is removed from X
/// (never written through: an earlier build's output there is a hardlink
/// of a store file), its parent directories are made real, tree outputs
/// are created; parameter files are written atomically
/// (VirtualActionInput.atomicallyWriteRelativeTo), except a runfiles
/// tree's empty files, which [`materialize_inputs`] placed.
pub(super) fn prepare_outputs(
    local: &crate::execroot::LocalRoot,
    spawn: &Action,
    outputs: &[PathBuf],
) -> Result<(), String> {
    let since = std::time::Instant::now();
    let result = prepare_outputs_untimed(local, spawn, outputs);
    prof::add(prof::PREPARE_OUTPUTS, since);
    result
}

fn prepare_outputs_untimed(
    local: &crate::execroot::LocalRoot,
    spawn: &Action,
    outputs: &[PathBuf],
) -> Result<(), String> {
    let _real = RealDirectories::enter();
    let state = state();
    let x = &local.x;
    for name in outputs {
        let _placing = placing(name);
        real_parents(x, name)?;
        let target = x.join(name);
        delete_output(local, &target)?;
        state.forget(name);
        if spawn.extra.tree_outputs.contains(name) {
            fs::create_dir(&target).map_err(|e| io_error("cannot create directory", &target, e))?;
        }
    }
    let roots = &spawn.extra.runfiles_roots;
    for (name, content) in &spawn.extra.param_files {
        if content.is_empty()
            && roots
                .iter()
                .any(|root| name.starts_with(root) && name != root)
        {
            continue;
        }
        let _placing = placing(name);
        real_parents(x, name)?;
        let temporary = local.temporary("param");
        write_file(&temporary, content, 0)?;
        replace(&temporary, &x.join(name))?;
        state.forget(name);
    }
    Ok(())
}

/// Remove an output at `target` (X path) without writing through it
/// (AbstractAction.deleteOutput, :514-543): a file or link is unlinked, a
/// directory moved aside and removed; when that fails (a read-only parent,
/// a process left it so), the parent directory — below X, always — is
/// made writable for its owner and the removal tried again.
fn delete_output(local: &crate::execroot::LocalRoot, target: &Path) -> Result<(), String> {
    let remove = || -> io::Result<()> {
        match fs::symlink_metadata(target) {
            Ok(metadata) if metadata.is_dir() => {
                let aside = local.temporary("stale");
                owner_writable(target, &metadata);
                fs::rename(target, &aside)?;
                let _ = crate::output_base::remove_tree(&aside);
                Ok(())
            }
            Ok(_) => fs::remove_file(target),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    };
    remove().or_else(|_| {
        if let Some(parent) = target
            .parent()
            .filter(|parent| parent.starts_with(&local.x))
            && let Ok(metadata) = fs::symlink_metadata(parent)
        {
            owner_writable(parent, &metadata);
        }
        remove().map_err(|e| io_error("cannot remove", target, e))
    })
}

/// After a successful spawn published its outputs into `cached`
/// (`actions/<key>`): each output back at its X path — a file as the
/// published inode, a tree as a real directory of the published inodes,
/// a symlink with its text — so the rest of the command finds it in X
/// like genuine's one output tree. Failures only cost a later placement.
pub(super) fn relink_published(local: &crate::execroot::LocalRoot, cached: &Path, action: &Action) {
    let since = std::time::Instant::now();
    relink_published_untimed(local, cached, action);
    prof::add(prof::RELINK, since);
}

fn relink_published_untimed(local: &crate::execroot::LocalRoot, cached: &Path, action: &Action) {
    let _real = RealDirectories::enter();
    let state = state();
    for name in &action.outputs {
        let _placing = placing(name);
        let published = cached.join("outputs").join(name);
        let target = local.x.join(name);
        let Ok(metadata) = fs::symlink_metadata(&published) else {
            continue;
        };
        let current = fs::symlink_metadata(&target).ok();
        if metadata.file_type().is_symlink() {
            let Ok(text) = fs::read_link(&published) else {
                continue;
            };
            if current.is_none()
                && let Ok(()) = real_parents(&local.x, name)
                && std::os::unix::fs::symlink(&text, &target).is_ok()
            {
                state.set(name, Placed::Link(text));
            }
        } else if metadata.is_dir() {
            let temporary = local.temporary("output");
            let linked = link_tree(&published, &temporary)
                .and_then(|directories| {
                    real_parents(&local.x, name)?;
                    replace(&temporary, &target)?;
                    seal_directories(&target, &directories)?;
                    Ok(())
                })
                .and_then(|()| {
                    fs::symlink_metadata(&target)
                        .map_err(|e| io_error("cannot inspect", &target, e))
                });
            match linked {
                Ok(root) => state.set(
                    name,
                    Placed::Relinked {
                        source: published,
                        placement: PublishedPlacement::Tree {
                            device: root.dev(),
                            inode: root.ino(),
                        },
                    },
                ),
                Err(_) => {
                    let _ = crate::output_base::remove_tree(&temporary);
                }
            }
        } else if metadata.is_file() {
            let same = current.as_ref().is_some_and(|current| {
                current.dev() == metadata.dev() && current.ino() == metadata.ino()
            });
            let placed = same || {
                let temporary = local.temporary("output");
                real_parents(&local.x, name).is_ok()
                    && hard_link(&published, &temporary).is_ok()
                    && replace(&temporary, &target).is_ok()
            };
            if placed && let Ok(now) = fs::symlink_metadata(&target) {
                state.set(
                    name,
                    Placed::Relinked {
                        source: published,
                        placement: PublishedPlacement::File {
                            device: now.dev(),
                            inode: now.ino(),
                        },
                    },
                );
            }
        }
    }
}

/// A real (writable) directory `destination` holding `source`'s files as
/// hardlinks (its symlinks as symlinks); its directories, to be sealed
/// once in place.
fn link_tree(source: &Path, destination: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut found = BTreeMap::new();
    if !walk(source, Path::new(""), &mut found) {
        return Err(format!("cannot read '{}'", source.display()));
    }
    fs::create_dir(destination).map_err(|e| io_error("cannot create", destination, e))?;
    let mut directories = BTreeSet::new();
    for (name, metadata) in &found {
        let from = source.join(name);
        let to = destination.join(name);
        if metadata.is_dir() {
            fs::create_dir(&to).map_err(|e| io_error("cannot create", &to, e))?;
            directories.insert(name.clone());
        } else if metadata.file_type().is_symlink() {
            let text = fs::read_link(&from).map_err(|e| io_error("cannot read link", &from, e))?;
            std::os::unix::fs::symlink(text, &to).map_err(|e| io_error("cannot link", &to, e))?;
        } else {
            hard_link(&from, &to).map_err(|e| io_error("cannot link", &to, e))?;
        }
    }
    Ok(directories)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("local-execroot-")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn suffixes_are_stripped_by_components() {
        let path = Path::new("/c/repositories/direct/trees/abc/pkg/f.txt");
        assert_eq!(
            strip_suffix(path, Path::new("pkg/f.txt")),
            Some(Path::new("/c/repositories/direct/trees/abc"))
        );
        assert_eq!(strip_suffix(path, Path::new("other/f.txt")), None);
        assert_eq!(
            strip_suffix(Path::new("/a/real.txt"), Path::new("link.txt")),
            None
        );
    }

    /// An ancestor that is a symlink (an earlier output tree's link into
    /// the action cache) is replaced by a real directory, never written
    /// through.
    #[test]
    fn parents_are_made_real_without_writing_through_links() {
        let temp = temp();
        let x = temp.path().join("x");
        let entry = temp.path().join("entry");
        fs::create_dir_all(x.join("bazel-out/k8/bin")).unwrap();
        fs::create_dir_all(&entry).unwrap();
        symlink(&entry, x.join("bazel-out/k8/bin/tool.runfiles")).unwrap();
        real_parents(&x, Path::new("bazel-out/k8/bin/tool.runfiles/_main/f")).unwrap();
        let runfiles = fs::symlink_metadata(x.join("bazel-out/k8/bin/tool.runfiles")).unwrap();
        assert!(runfiles.is_dir() && !runfiles.file_type().is_symlink());
        assert!(x.join("bazel-out/k8/bin/tool.runfiles/_main").is_dir());
        assert_eq!(fs::read_dir(&entry).unwrap().count(), 0);
    }

    /// A directory replaces a link or a file, and a read-only directory is
    /// replaced (moved aside, removed) without following anything.
    #[test]
    fn replacements_take_any_kind_of_entry() {
        let temp = temp();
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("kept"), "k").unwrap();
        let target = temp.path().join("target");
        symlink(&outside, &target).unwrap();
        let new = temp.path().join("new");
        fs::create_dir(&new).unwrap();
        fs::write(new.join("f"), "1").unwrap();
        replace(&new, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("f")).unwrap(), "1");
        // A sealed directory holding a link out.
        symlink(&outside, target.join("link")).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();
        let newer = temp.path().join("newer");
        fs::create_dir(&newer).unwrap();
        replace(&newer, &target).unwrap();
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "k");
        // The old placement stays where the temporary was (a spawn reading
        // it keeps its entries; the temporaries go at the command's end).
        assert!(fs::symlink_metadata(newer.join("link")).is_ok_and(|m| m.file_type().is_symlink()));
        // A file over a file.
        let file = temp.path().join("file");
        fs::write(&file, "old").unwrap();
        let fresh = temp.path().join("fresh");
        fs::write(&fresh, "new").unwrap();
        replace(&fresh, &file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
    }

    /// P11 NIT: a placement swapped out stays while a spawn that started
    /// before it was retired runs (its working directory may be there);
    /// re-placing the path again removes the leftovers no running spawn can
    /// be in, never the newest one.
    #[test]
    fn leftover_placements_are_kept_while_a_spawn_may_use_them() {
        let mut generations = Generations {
            next: 0,
            running: BTreeSet::new(),
            leftovers: BTreeMap::new(),
        };
        let target = Path::new("/x/bazel-out/k8/bin/tool.runfiles");
        let leftover = |n: u32| PathBuf::from(format!("/x/.tmp/runfiles-{n}"));
        // A spawn started before two re-placements: both kept.
        let early = generations.start();
        assert!(generations.retire(target, leftover(1)).is_empty());
        assert!(generations.retire(target, leftover(2)).is_empty());
        generations.running.remove(&early);
        // A spawn started after them: the next re-placement removes both;
        // the one retired while it runs is kept.
        let late = generations.start();
        assert_eq!(
            generations.retire(target, leftover(3)),
            vec![leftover(1), leftover(2)]
        );
        assert!(generations.retire(target, leftover(4)).is_empty());
        // Another path's leftovers are its own.
        let other = Path::new("/x/bazel-out/k8/bin/other.runfiles");
        assert!(generations.retire(other, leftover(9)).is_empty());
        generations.running.remove(&late);
        // None runs: every earlier leftover goes, the newest stays.
        assert_eq!(
            generations.retire(target, leftover(5)),
            vec![leftover(3), leftover(4)]
        );
        assert_eq!(generations.leftovers[target], vec![(7, leftover(5))]);
        assert_eq!(generations.leftovers[other], vec![(6, leftover(9))]);
    }

    /// Through [`replace`]: leftovers kept while this test's spawn, started
    /// before them, runs; removed at the next re-placement of the path
    /// after it ended.
    #[test]
    fn a_path_placed_again_drops_its_unused_leftovers() {
        let temp = temp();
        let target = temp.path().join("x/tool.runfiles");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("v0"), "").unwrap();
        let place = |n: usize| -> PathBuf {
            let new = temp.path().join(format!("tmp/runfiles-{n}"));
            fs::create_dir_all(&new).unwrap();
            fs::write(new.join(format!("v{n}")), "").unwrap();
            replace(&new, &target).unwrap();
            new
        };
        let spawn = RunningSpawn::enter();
        let first = place(1);
        let second = place(2);
        assert!(first.join("v0").exists() && second.join("v1").exists());
        drop(spawn);
        let third = place(3);
        // (Kept instead if another test's spawn started before still runs.)
        if generations().running.is_empty() {
            assert!(!first.exists() && !second.exists());
        }
        assert!(third.join("v2").exists() && target.join("v3").exists());
    }

    /// A runfiles directory is kept only when it holds exactly the wanted
    /// links (with their texts), empty files and the directories above.
    #[test]
    fn runfiles_directories_are_compared_exactly() {
        let temp = temp();
        let root = temp.path().join("tool.runfiles");
        fs::create_dir_all(root.join("_main/pkg")).unwrap();
        symlink("/x/gen.txt", root.join("_main/pkg/gen.txt")).unwrap();
        fs::write(root.join("_main/pkg/__init__.py"), "").unwrap();
        let entries = vec![
            (
                PathBuf::from("_main/pkg/gen.txt"),
                RunfileEntry::Link(PathBuf::from("/x/gen.txt")),
            ),
            (PathBuf::from("_main/pkg/__init__.py"), RunfileEntry::Empty),
        ];
        assert!(runfiles_hold(&root, &entries));
        let other = vec![(
            PathBuf::from("_main/pkg/gen.txt"),
            RunfileEntry::Link(PathBuf::from("/y/gen.txt")),
        )];
        assert!(!runfiles_hold(&root, &other));
        fs::write(root.join("_main/extra"), "").unwrap();
        assert!(!runfiles_hold(&root, &entries));
    }

    /// A placed tree at `<temp>/x/tree` of `a.txt` and `sub/b.txt`, each a
    /// hardlink of its store file in `<temp>/cas`, directories sealed like a
    /// placement's. `settle`: once the filesystem's clock has moved past
    /// the directories' recorded times (a file changed now gets a later
    /// change time: [`after_recorded_times`]), checked as by a check the
    /// racy margin later (settled where the clock is local: Linux).
    fn placed_tree(temp: &Path, settle: bool) -> (PathBuf, PathBuf, PlacedTree) {
        let cas = temp.join("cas");
        let target = temp.join("x/tree");
        fs::create_dir_all(&cas).unwrap();
        fs::create_dir_all(target.join("sub")).unwrap();
        let relatives = [PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")];
        let inputs: Vec<Input> = relatives
            .iter()
            .map(|relative| {
                let content = relative.to_string_lossy().into_owned();
                let input = Input {
                    path: temp.join("published/tree").join(relative),
                    digest: digest(content.as_bytes()),
                    size: content.len() as u64,
                    executable: 0,
                    mode: 0o444,
                };
                let blob = blob_path(&cas, &input);
                fs::write(&blob, &content).unwrap();
                fs::set_permissions(&blob, fs::Permissions::from_mode(0o444)).unwrap();
                fs::hard_link(&blob, target.join(relative)).unwrap();
                input
            })
            .collect();
        let directories: BTreeSet<PathBuf> = [PathBuf::from("sub")].into();
        seal_directories(&target, &directories).unwrap();
        let wanted: Vec<WantedTreeFile> = relatives
            .iter()
            .zip(&inputs)
            .map(|(relative, input)| {
                let store = blob_path(&cas, input);
                let metadata = fs::symlink_metadata(&store).unwrap();
                WantedTreeFile {
                    relative,
                    input,
                    ordinal: 0,
                    store,
                    metadata,
                }
            })
            .collect();
        let placed = PlacedTree::record(
            &target,
            &temp.join("published/tree"),
            &cas,
            &directories,
            &wanted,
        )
        .unwrap_or_else(|_| panic!("recorded"));
        if settle {
            after_recorded_times(temp, &placed);
            let later =
                SystemTime::now() + crate::digest_memo::RACY_MARGIN + Duration::from_secs(1);
            assert!(placed.still_in_place_at(&target, later));
            assert_eq!(
                placed.settled.load(Ordering::Acquire),
                local_clock_device(placed.device, &target)
            );
        }
        (target, cas, placed)
    }

    /// Wait until a change made now stamps a later change time than every
    /// directory of `placed` recorded (the filesystem's clock is coarse):
    /// touch a probe file below `temp` until its change time is later.
    fn after_recorded_times(temp: &Path, placed: &PlacedTree) {
        let latest = placed
            .directories
            .iter()
            .map(|directory| directory.ctime.max(directory.mtime))
            .max()
            .unwrap();
        let probe = temp.join("clock-probe");
        fs::write(&probe, "").unwrap();
        for mode in [0o600, 0o644].into_iter().cycle() {
            fs::set_permissions(&probe, fs::Permissions::from_mode(mode)).unwrap();
            let now = fs::symlink_metadata(&probe).unwrap();
            if (now.ctime(), now.ctime_nsec()) > latest {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn writable(path: &Path) {
        let mode = fs::symlink_metadata(path).unwrap().permissions().mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200)).unwrap();
    }

    /// Every directory below `root` writable again (the temporary
    /// directory can be removed).
    fn unseal(root: &Path) {
        let mut found = BTreeMap::new();
        walk(root, Path::new(""), &mut found);
        for (name, metadata) in found {
            if metadata.is_dir() {
                writable(&root.join(name));
            }
        }
    }

    /// Review S2 with the tree shortcut (P11): a placed tree is taken again
    /// while its directories are unchanged — once settled, without reading
    /// its files — and each of its files is checked after the process. A
    /// file replaced by `mv` and a file added to a subdirectory move their
    /// directory (the placement is not taken again); a file changed in
    /// place (`chmod` and a write, no directory moves) is found by the check
    /// after the process, which removes its damaged store file.
    #[test]
    fn placed_trees_are_checked_by_their_directories_and_after_by_their_files() {
        // A placement whose directories are settled is checked by its
        // directories alone where the filesystem is stamped by this host's
        // clock (local_clock_device: Linux, not on a network or FUSE
        // filesystem); elsewhere (macOS: reuse::local_clock_path) its
        // placements never settle and every check reads the files too.
        // Unchanged: taken again (settled where the clock is local, by the
        // check the racy margin after its record, placed_tree), nothing
        // modified.
        let mut temps = vec![temp()];
        let (target, _, placed) = placed_tree(temps[0].path(), true);
        let settles = local_clock_device(placed.device, &target);
        assert_eq!(placed.settled.load(Ordering::Acquire), settles);
        assert!(placed.still_in_place(&target));
        assert!(placed.modifications(&target).is_empty());
        // A placement just made is not settled: its directories' change
        // times are now.
        temps.push(temp());
        let (target, _, placed) = placed_tree(temps.last().unwrap().path(), false);
        assert!(placed.still_in_place(&target));
        assert!(!placed.settled.load(Ordering::Acquire));

        // A file replaced via mv.
        temps.push(temp());
        let (target, _, placed) = placed_tree(temps.last().unwrap().path(), true);
        assert!(placed.still_in_place(&target));
        writable(&target.join("sub"));
        fs::write(target.join("sub/new"), "replaced").unwrap();
        fs::rename(target.join("sub/new"), target.join("sub/b.txt")).unwrap();
        assert!(!placed.still_in_place(&target));

        // A file added to a subdirectory.
        temps.push(temp());
        let (target, _, placed) = placed_tree(temps.last().unwrap().path(), true);
        assert!(placed.still_in_place(&target));
        writable(&target.join("sub"));
        fs::write(target.join("sub/added.txt"), "added").unwrap();
        assert!(!placed.still_in_place(&target));

        // Review NIT 3: a file replaced and its directory's modification
        // time put back (`cp -a`, `rsync -a`): the change time moved.
        temps.push(temp());
        let (target, _, placed) = placed_tree(temps.last().unwrap().path(), true);
        assert!(placed.still_in_place(&target));
        let sub = target.join("sub");
        let recorded = placed.directories[placed.directories.len() - 1].mtime;
        writable(&sub);
        fs::write(sub.join("new"), "sub/b.txt").unwrap();
        fs::rename(sub.join("new"), sub.join("b.txt")).unwrap();
        set_mtime(&sub, recorded);
        let now = fs::symlink_metadata(&sub).unwrap();
        assert_eq!((now.mtime(), now.mtime_nsec()), recorded);
        assert!(!placed.still_in_place(&target));

        // A file changed in place: no directory moves (taken again where
        // settled); the check after the process finds it, removes its
        // store file, and the placement is not taken again.
        temps.push(temp());
        let (target, cas, placed) = placed_tree(temps.last().unwrap().path(), true);
        assert!(placed.still_in_place(&target));
        writable(&target.join("sub/b.txt"));
        fs::write(target.join("sub/b.txt"), "sub/b.tx!").unwrap();
        assert_eq!(
            placed.still_in_place(&target),
            settles,
            "no directory moved"
        );
        assert_eq!(
            placed.modifications(&target),
            vec![PathBuf::from("sub/b.txt")]
        );
        let store = blob_path(
            &cas,
            &Input {
                path: PathBuf::new(),
                digest: digest(b"sub/b.txt"),
                size: 9,
                executable: 0,
                mode: 0o444,
            },
        );
        assert!(
            fs::symlink_metadata(&store).is_err(),
            "damaged store file removed"
        );
        assert!(!placed.still_in_place(&target), "damaged");

        // Review NIT 4: another spawn holding the same placement, whose own
        // check can no longer see the change — the file and its store file
        // made again as other inodes meanwhile (a placement after the
        // removal) — still reports it.
        // (Both made while the damaged inode still has its link in X: no
        // inode number of theirs is the recorded one.)
        fs::write(&store, "sub/b.txt").unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o444)).unwrap();
        writable(&target.join("sub"));
        fs::write(target.join("sub/new"), "sub/b.txt").unwrap();
        fs::set_permissions(target.join("sub/new"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::rename(target.join("sub/new"), target.join("sub/b.txt")).unwrap();
        assert_eq!(
            placed.modifications(&target),
            vec![PathBuf::from("sub/b.txt")]
        );

        // Not settled (its directories' times recent): a file replaced in
        // the same timestamp tick is found by its inode (and the
        // directory's change time).
        temps.push(temp());
        let (target, _, placed) = placed_tree(temps.last().unwrap().path(), false);
        writable(&target.join("sub"));
        fs::write(target.join("sub/new"), "replaced").unwrap();
        fs::rename(target.join("sub/new"), target.join("sub/b.txt")).unwrap();
        let recorded = placed.directories[placed.directories.len() - 1].mtime;
        set_mtime(&target.join("sub"), recorded);
        assert!(!placed.settled.load(Ordering::Acquire));
        assert!(!placed.still_in_place(&target));
        for temp in &temps {
            unseal(temp.path());
        }
    }

    /// Set `path`'s access and modification time (not following a link).
    fn set_mtime(path: &Path, (seconds, nanoseconds): (i64, i64)) {
        let time = rustix::fs::Timespec {
            tv_sec: seconds,
            tv_nsec: nanoseconds,
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &rustix::fs::Timestamps {
                last_access: time,
                last_modification: time,
            },
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    /// Distinct artifacts of one content get ordinals in the order they
    /// were first placed; an artifact keeps its ordinal.
    #[test]
    fn ordinals_are_per_artifact_and_command() {
        reset();
        let input = |path: &str| Input {
            path: PathBuf::from(path),
            digest: Sha256Digest([1; 32]),
            size: 5,
            executable: 0o111,
            mode: 0o555,
        };
        let state = state();
        assert_eq!(state.ordinal(&input("/c/actions/a/outputs/x")), 0);
        assert_eq!(state.ordinal(&input("/c/actions/b/outputs/y")), 1);
        assert_eq!(state.ordinal(&input("/c/actions/a/outputs/x")), 0);
        reset();
        assert_eq!(super::state().ordinal(&input("/c/actions/b/outputs/y")), 0);
        reset();
    }
}
