//! One collection of a cache (docs/CACHE_GC.md): scan, decide, remove.
//!
//! Runs under the exclusive cache lock (crate::cache_gc): no other bazel-rs
//! process of this or a later version uses the cache meanwhile. Earlier
//! binaries take no such lock; the per-entry locks they do take (action,
//! test, repository publication and slot locks) are tried without waiting
//! before an entry goes, and temporaries are only removed a day after their
//! last change. Or concurrently ([`collect_shared`]): the cache lock shared,
//! other commands running; then only action entries, test results and
//! unlinked blobs that no live command can be using go (the use protocol of
//! docs/CACHE_GC.md), and the state of deleted worktrees under its own
//! lock.
//!
//! Crash safety: an entry leaves the cache by one rename into the trash
//! (`<cache>/gc/trash`), or, for a unit of several paths, by removing the
//! paths that make it trusted first (a repository tree's specification
//! pointers, slot and manifest before the tree): whatever a killed
//! collection left is an entry that is either complete or not trusted (a
//! miss: re-executed or fetched again), and the trash and the orphans are
//! removed by the next collection.

use super::{Budget, Policy, TreeKind};
use crate::file_lock::Held;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long a temporary (an execution root, a staging or trash directory, a
/// `.tmp` file) must be unchanged before it counts as abandoned.
pub const STALE_TEMPORARY: Duration = Duration::from_secs(24 * 60 * 60);
/// Automatic collections start sizing new entries for at most this long
/// (an entry started is sized whole; what is left is sized by the next
/// collection, and the size budget waits until all are).
const AUTOMATIC_SIZING: Duration = Duration::from_secs(1);
/// Automatic collections empty the trash for at most this long (half of it
/// before removing, all of it after).
const AUTOMATIC_TRASH: Duration = Duration::from_secs(1);
/// Automatic collections remove for at most this long (what is left waits
/// for the next command) — or, after a scan that took longer, as long as
/// the scan took, up to [`AUTOMATIC_REMOVAL_MAX`]: the overhead per
/// removed entry stays bounded on a huge cache.
const AUTOMATIC_REMOVAL: Duration = Duration::from_secs(1);
const AUTOMATIC_REMOVAL_MAX: Duration = Duration::from_secs(5);
/// A concurrent collection removes in batches of at most this long, each
/// under the admission lock (a command starting meanwhile waits).
const BATCH: Duration = Duration::from_millis(50);
/// The pause between two batches ([`BATCH`]): commands waiting to register
/// get the admission lock.
const BATCH_GAP: Duration = Duration::from_millis(20);
/// `O_NOATIME`: the collector's reads never make an entry look used.
const NOATIME: i32 = 0o1_000_000;

/// Version 2 (with the linked part) has a name of its own: binaries of
/// version 1 keep theirs, and neither overwrites the other's.
const INDEX: &str = "index2";
const INDEX_MAGIC: &[u8; 8] = b"BZRSGCIX";
const INDEX_VERSION: u32 = 2;

/// How a collection runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// At the end of a command: bounded time, silent unless it removed
    /// something.
    Automatic,
    /// `bazel-rs gc`: unbounded; `dry_run` removes nothing.
    Explicit { dry_run: bool },
}

/// What one category of the cache held and lost.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Category {
    pub entries: u64,
    pub bytes: u64,
    pub deleted: u64,
    pub deleted_bytes: u64,
}

/// What a collection found and removed.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub total_entries: u64,
    pub total_bytes: u64,
    pub deleted_entries: u64,
    pub deleted_bytes: u64,
    pub categories: BTreeMap<&'static str, Category>,
    /// The size budget applied (None: none, or not all entries were sized).
    pub budget: Option<u64>,
    /// Whether every entry's size is known (else the budget waits).
    pub sized: bool,
    /// Sizing is unfinished and what it measured so far already exceeds
    /// this budget (the automatic line says so).
    pub sizing_over: Option<u64>,
    /// Sizing is unfinished: (entries sized, entries to size: actions,
    /// tests and trees). The budget applied to the known sizes.
    pub sizing: Option<(u64, u64)>,
    /// The budget's walk stopped at an unsized entry, or an unsized action
    /// or test went by age: the known remainder is no bound of the true
    /// one, so neither the ceiling nor pressure was decided on it.
    pub cut: bool,
    /// Entries left because an earlier binary held their lock.
    pub busy: u64,
    /// Whether the trash was emptied.
    pub trash_emptied: bool,
    /// The hard ceiling (twice the budget) and whether the cache was above
    /// it after the soft pass (then the window was no protection).
    pub ceiling: Option<u64>,
    pub over_ceiling: bool,
    /// The automatic ceiling waits for complete sizing (no in-window trim
    /// meanwhile: docs/CACHE_GC.md, "The free-space ceiling").
    pub ceiling_once_sized: bool,
    /// Over the ceiling, and still above it after the in-window walk took
    /// all it may: what is left (trees inside the window, this command's
    /// entries, what live commands may use).
    pub in_use_over: Option<u64>,
    /// The ceiling rule went on from the last collection, whose time ran
    /// out (the cache is between the budget and the ceiling now).
    pub trim_continued: bool,
    /// What the cache holds after the collection (its trash emptied).
    pub remaining: u64,
    /// A concurrent collection: the other live commands when it started.
    pub concurrent: Option<usize>,
    /// Why removing stopped early.
    pub stopped: Option<&'static str>,
    pub dry_run: bool,
    pub elapsed: Duration,
    /// Wall time by phase (`gc` prints it; automatic collections under
    /// `BAZEL_RS_CACHE_GC_TIMING=1`).
    pub phases: Vec<(&'static str, Duration)>,
}

impl Report {
    /// The phase times: `scan 0.91 s, decide 0.01 s, ...`.
    pub fn phase_summary(&self) -> String {
        self.phases
            .iter()
            .map(|(name, time)| format!("{name} {:.2} s", time.as_secs_f64()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// One line, like DiskCacheGarbageCollector.CollectionStats.displayString.
    pub fn summary(&self) -> String {
        format!(
            "{} {} of {} entries, {} {} of {} in {:.2} s{}",
            if self.dry_run {
                "would delete"
            } else {
                "deleted"
            },
            self.deleted_entries,
            self.total_entries,
            if self.dry_run {
                "reclaiming"
            } else {
                "reclaimed"
            },
            super::display_bytes(self.deleted_bytes),
            super::display_bytes(self.total_bytes),
            self.elapsed.as_secs_f64(),
            if self.busy > 0 {
                format!(" ({} entries in use were kept)", self.busy)
            } else {
                String::new()
            }
        )
    }

    /// The line an automatic collection prints (None: nothing to say).
    pub fn automatic_line(&self) -> Option<String> {
        if let Some(budget) = self.sizing_over
            && self.deleted_entries == 0
            && !self.over_ceiling
            && self.stopped.is_none()
        {
            let (done, all) = self.sizing.unwrap_or_default();
            return Some(format!(
                "sizing the cache: {} measured so far ({done} of {all} entries sized), \
                 over the budget of {} (the next command continues)",
                super::display_bytes(self.total_bytes),
                super::display_bytes(budget)
            ));
        }
        if self.deleted_entries == 0 && !self.over_ceiling && self.stopped.is_none() {
            return None;
        }
        let mut detail = Vec::new();
        if let Some((done, all)) = self.sizing {
            detail.push(format!("sizing: {done} of {all} entries sized so far"));
        }
        if let Some(budget) = self.budget {
            detail.push(format!("budget {}", super::display_bytes(budget)));
        }
        match (self.ceiling, self.in_use_over) {
            (Some(ceiling), Some(in_use)) if self.over_ceiling => detail.push(format!(
                "over the hard ceiling of {}; {} left in use",
                super::display_bytes(ceiling),
                super::display_bytes(in_use)
            )),
            (Some(ceiling), None) if self.over_ceiling => detail.push(format!(
                "{} the hard ceiling of {}",
                if self.trim_continued {
                    "trimming on from above"
                } else {
                    "over"
                },
                super::display_bytes(ceiling)
            )),
            (Some(ceiling), _) => {
                detail.push(format!("hard ceiling {}", super::display_bytes(ceiling)));
            }
            (None, _) if self.ceiling_once_sized => {
                detail.push("hard ceiling once sized".to_owned());
            }
            (None, _) => {}
        }
        let mut line = self.summary();
        if !detail.is_empty() {
            // `(sizing: …; budget …, over …)`
            let (sizing, rest): (Vec<&String>, Vec<&String>) =
                detail.iter().partition(|part| part.starts_with("sizing: "));
            let rest = rest
                .iter()
                .map(|part| part.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let parts: Vec<String> = sizing
                .into_iter()
                .cloned()
                .chain((!rest.is_empty()).then_some(rest))
                .collect();
            line.push_str(&format!(" ({})", parts.join("; ")));
        }
        match self.concurrent {
            Some(1) => line.push_str("; while 1 other command used the cache"),
            Some(others) => {
                line.push_str(&format!("; while {others} other commands used the cache"));
            }
            None => {}
        }
        if let Some(reason) = self.stopped {
            line.push_str(&format!("; stopped: {reason}"));
        }
        Some(line)
    }

    fn count(&mut self, category: &'static str, bytes: u64) {
        let entry = self.categories.entry(category).or_default();
        entry.entries += 1;
        entry.bytes += bytes;
        self.total_entries += 1;
        self.total_bytes += bytes;
    }

    fn deleted(&mut self, category: &'static str, bytes: u64) {
        let entry = self.categories.entry(category).or_default();
        entry.deleted += 1;
        entry.deleted_bytes += bytes;
        self.deleted_entries += 1;
        self.deleted_bytes += bytes;
    }
}

/// What an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Kind {
    Action,
    Test,
    Download,
    Tree(TreeKind),
    Blob,
}

impl Kind {
    fn category(self) -> &'static str {
        match self {
            Self::Action => "actions",
            Self::Test => "tests",
            Self::Download => "downloads",
            Self::Tree(_) => "repositories",
            Self::Blob => "cas",
        }
    }

    /// The index code of the entry's size record.
    fn code(self) -> u8 {
        match self {
            Self::Action => 0,
            Self::Test => 1,
            Self::Download => 2,
            Self::Tree(TreeKind::Direct) => 3,
            Self::Tree(TreeKind::Registry) => 4,
            Self::Tree(TreeKind::Git) => 5,
            Self::Tree(TreeKind::Builtin) => 6,
            Self::Blob => 9,
        }
    }
}

/// Index codes of records that are no entries.
const CODE_POINTER: u8 = 7;
const CODE_SLOT: u8 = 8;

/// A file whose state stands for an entry's: the entry is removed only when
/// it still shows the state the scan saw.
/// Its path is derived from the entry's kind and name
/// ([`Context::anchor_path`]): a million entries keep no paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Anchor {
    ino: u64,
    mtime: i64,
}

impl Anchor {
    fn of(metadata: &Meta) -> Self {
        Self {
            ino: metadata.ino,
            mtime: metadata.mtime_ns,
        }
    }

    fn unchanged(&self, path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.ino() == self.ino && mtime_ns(&metadata) == self.mtime)
    }
}

/// What the scan needs of an `lstat`, taken relative to a directory's
/// descriptor (one path component per lookup: absolute lookups serialize
/// on overlay file systems, crate::dir_stamps).
#[derive(Clone, Copy, Debug)]
struct Meta {
    dev: u64,
    ino: u64,
    nlink: u64,
    file: bool,
    /// Bytes of its blocks.
    bytes: u64,
    atime: i64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}

impl Meta {
    // The field types differ between platforms (macOS: 16-bit links and
    // modes).
    #[allow(clippy::useless_conversion)]
    fn of(stat: &rustix::fs::Stat) -> Self {
        let ns = |secs: i64, nanos: i64| secs.saturating_mul(1_000_000_000).saturating_add(nanos);
        let mtime = i64::from(stat.st_mtime);
        let ctime = i64::from(stat.st_ctime);
        Self {
            dev: crate::platform::stat_dev(stat),
            ino: u64::from(stat.st_ino),
            nlink: u64::from(stat.st_nlink),
            file: rustix::fs::FileType::from_raw_mode(stat.st_mode.into())
                == rustix::fs::FileType::RegularFile,
            bytes: u64::try_from(stat.st_blocks)
                .unwrap_or(0)
                .saturating_mul(512),
            atime: i64::from(stat.st_atime),
            mtime,
            mtime_ns: ns(mtime, i64::try_from(stat.st_mtime_nsec).unwrap_or(0)),
            ctime,
            ctime_ns: ns(ctime, i64::try_from(stat.st_ctime_nsec).unwrap_or(0)),
        }
    }

    /// `name` (relative) below the directory open as `directory`.
    fn at(directory: &File, name: &str) -> std::io::Result<Self> {
        rustix::fs::statat(directory, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .map(|stat| Self::of(&stat))
            .map_err(Into::into)
    }

    fn last_use(&self) -> i64 {
        self.atime.max(self.mtime)
    }

    /// One link's share of its blocks ([`share`]).
    fn share(&self) -> u64 {
        if self.file {
            self.bytes / self.nlink.max(1)
        } else {
            self.bytes
        }
    }
}

/// One collectable entry.
#[derive(Clone, Debug)]
struct Item {
    kind: Kind,
    /// The action or test key, `<algorithm>/<hex>`, the tree identity or the
    /// blob name.
    name: String,
    /// Seconds since the epoch.
    last_use: i64,
    size: Option<u64>,
    anchor: Option<Anchor>,
    /// Direct trees: the store trees its bytes name (`direct/trees/<id>`).
    refs: Vec<String>,
    /// Blobs: the link count when scanned.
    links: u64,
    /// Blobs: (device, inode).
    inode: (u64, u64),
    /// What a live command's use moves: entries' last use as scanned; blobs'
    /// ctime (and atime, mtime), also when `last_use` is a removed entry's.
    mark: i64,
    /// Blobs: the ctime when scanned (ns).
    ctime: i64,
    /// Entries: what removing them frees besides their size (the CAS
    /// links of their outputs, [`disk_usage`]).
    linked: u64,
    /// Registry and builtin trees: their manifest's share (beside the tree,
    /// part of its size once sized).
    manifest_share: u64,
}

impl Item {
    /// An unsized direct tree: what it names (`refs`) is read only when
    /// some tree is to be removed ([`collect_at`], the closure step).
    fn refs_unread(&self) -> bool {
        self.kind == Kind::Tree(TreeKind::Direct) && self.size.is_none()
    }
}

/// Something removed whatever the policy: an abandoned temporary, a dangling
/// pointer or link, an orphaned manifest, the state of a deleted worktree.
#[derive(Clone, Debug)]
struct Sweep {
    path: PathBuf,
    category: &'static str,
    /// For a slot (link or directory): its repository's canonical name,
    /// whose writer lock is taken first.
    slot: Option<String>,
    /// Remove this too (a worktree's record).
    also: Option<PathBuf>,
    /// A sibling name (docs/REPOSITORY_SIBLING_NAMES.md): removed only if
    /// it is still dangling and stale right before (a concurrent spawn may
    /// have bound it again since the scan).
    sibling_name: bool,
    /// The state of a deleted worktree, an orphaned `affected` worktree:
    /// removed under this lock and while that path is still gone.
    guard: Option<Guard>,
}

#[derive(Clone, Debug)]
struct Guard {
    /// Tried exclusively without waiting (created when missing), never
    /// removed while the guarded directory holds anything else.
    lock: PathBuf,
    /// Must still not exist right before the removal.
    gone: PathBuf,
    /// The lock is inside the directory (a state's output base lock): the
    /// directory is emptied but for it; the rest goes in an exclusive
    /// collection.
    inside: bool,
}

#[derive(Serialize, Deserialize)]
struct IndexRecord {
    code: u8,
    name: String,
    ino: u64,
    mtime: i64,
    size: u64,
    refs: Vec<String>,
    /// Entries: [`disk_usage`]'s linked part.
    linked: u64,
}

#[derive(Default)]
struct Index {
    records: HashMap<(u8, String), IndexRecord>,
}

impl Index {
    fn read(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let header = INDEX_MAGIC.len() + 4 + 8;
        if bytes.len() < header
            || &bytes[..8] != INDEX_MAGIC
            || bytes[8..12] != INDEX_VERSION.to_le_bytes()
            || bytes[12..20] != blake3::hash(&bytes[header..]).as_bytes()[..8]
        {
            return Self::default();
        }
        let Ok(records) = postcard::from_bytes::<Vec<IndexRecord>>(&bytes[header..]) else {
            return Self::default();
        };
        Self {
            records: records
                .into_iter()
                .map(|record| ((record.code, record.name.clone()), record))
                .collect(),
        }
    }

    fn write(path: &Path, records: &[IndexRecord]) {
        let Ok(body) = postcard::to_stdvec(records) else {
            return;
        };
        let mut bytes = Vec::with_capacity(20 + body.len());
        bytes.extend_from_slice(INDEX_MAGIC);
        bytes.extend_from_slice(&INDEX_VERSION.to_le_bytes());
        bytes.extend_from_slice(&blake3::hash(&body).as_bytes()[..8]);
        bytes.extend_from_slice(&body);
        let temporary = path.with_file_name(format!(".tmp-index-{}", std::process::id()));
        if fs::write(&temporary, &bytes).is_err() || fs::rename(&temporary, path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }

    /// The record of `code`/`name` if `anchor` still shows its state.
    fn get(&self, code: u8, name: &str, ino: u64, mtime: i64) -> Option<&IndexRecord> {
        self.records
            .get(&(code, name.to_owned()))
            .filter(|record| record.ino == ino && record.mtime == mtime)
    }
}

fn mtime_ns(metadata: &fs::Metadata) -> i64 {
    metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec())
}

fn ctime_ns(metadata: &fs::Metadata) -> i64 {
    metadata
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec())
}

fn now_secs() -> i64 {
    super::now_secs()
}

fn hex64(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The names in `directory` with whether each is a directory (never
/// following links); nothing when it cannot be read.
fn list(directory: &Path) -> Vec<(String, Option<fs::FileType>)> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            Some((name, entry.file_type().ok()))
        })
        .collect()
}

/// The bytes `path` occupies (never following links): every file's blocks
/// shared by its links, so that the sizes of all the cache's entries add up
/// to what the cache occupies.
/// Entries are inspected relative to their directory's descriptor (one
/// component per lookup: absolute-path lookups serialize on overlay file
/// systems, crate::dir_stamps). None when `deadline` passed first.
fn disk_size(path: &Path, deadline: Option<Instant>) -> Option<u64> {
    disk_usage(path, deadline).map(|(size, _)| size)
}

/// [`disk_size`], and what removing `path` frees besides: the other link's
/// share of every file with two links (an action output's other link is
/// its CAS blob, which nothing links then and which goes too).
fn disk_usage(path: &Path, deadline: Option<Instant>) -> Option<(u64, u64)> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Some((0, 0));
    };
    let other = |metadata: &fs::Metadata| {
        if metadata.is_file() && metadata.nlink() == 2 {
            metadata.blocks().saturating_mul(512) - share(metadata)
        } else {
            0
        }
    };
    let mut total = share(&metadata);
    let mut linked = other(&metadata);
    if !metadata.is_dir() {
        return Some((total, linked));
    }
    let mut pending = vec![path.to_path_buf()];
    let mut seen = 0u32;
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            seen = seen.wrapping_add(1);
            if seen.is_multiple_of(1024)
                && deadline.is_some_and(|deadline| Instant::now() > deadline)
            {
                return None;
            }
            // DirEntry::metadata: fstatat on the directory, no follow.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            total += share(&metadata);
            linked += other(&metadata);
            if metadata.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Some((total, linked))
}

/// Read `path` without changing its access time.
fn read_quietly(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(NOATIME);
    let mut file = options.open(path).or_else(|_| File::open(path))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// One link's share of a file's blocks.
fn share(metadata: &fs::Metadata) -> u64 {
    let bytes = metadata.blocks().saturating_mul(512);
    if metadata.is_file() {
        bytes / metadata.nlink().max(1)
    } else {
        bytes
    }
}

fn last_use(metadata: &fs::Metadata) -> i64 {
    metadata.atime().max(metadata.mtime())
}

/// Read the identity a specification pointer names.
fn pointer_identity(path: &Path) -> Option<String> {
    let bytes = read_quietly(path).ok()?;
    let key = b"\"identity\":\"";
    let at = memchr::memmem::find(&bytes, key)? + key.len();
    let identity = std::str::from_utf8(bytes.get(at..at + 64)?).ok()?;
    hex64(identity).then(|| identity.to_owned())
}

/// The store trees a direct manifest's `refs` name.
fn manifest_refs(path: &Path) -> Vec<String> {
    let Ok(bytes) = read_quietly(path) else {
        return Vec::new();
    };
    let key = b"\"refs\":[";
    let Some(at) = memchr::memmem::rfind(&bytes, key) else {
        return Vec::new();
    };
    let rest = &bytes[at + key.len()..];
    let Some(end) = memchr::memchr(b']', rest) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&rest[..end])
        .split(',')
        .map(|item| item.trim().trim_matches('"').to_owned())
        .filter(|item| !item.is_empty())
        .collect()
}

/// A mutable slot's marker: (identity, canonical name).
fn read_marker(path: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "bazel-rs repository directory marker 1" {
        return None;
    }
    let identity = lines.next()?;
    let canonical = lines.next()?;
    hex64(identity).then(|| (identity.to_owned(), canonical.to_owned()))
}

/// Try a lock file without waiting (never creating or removing it): true
/// when it is free or does not exist. The returned file holds it (unlocked
/// explicitly when dropped, crate::file_lock).
fn try_lock(path: &Path) -> Result<Option<Held>, ()> {
    match File::open(path) {
        Ok(file) => match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Held::new(file))),
            Err(_) => Err(()),
        },
        Err(_) => Ok(None),
    }
}

/// The scan of one cache.
struct Scan {
    items: Vec<Item>,
    sweeps: Vec<Sweep>,
    /// Direct tree identity -> the specification pointers naming it.
    pointers: HashMap<String, Vec<PathBuf>>,
    /// Direct tree identity -> the slots linking it (canonical names).
    links: HashMap<String, Vec<String>>,
    /// Direct tree identity -> (canonical name, marker, slot size).
    mutable: HashMap<String, Vec<(String, PathBuf, u64)>>,
    index: Vec<IndexRecord>,
    /// Wall time by part of the scan.
    phases: Vec<(&'static str, Duration)>,
}

struct Context<'a> {
    cache: &'a Path,
    store: PathBuf,
    now: i64,
    stale: i64,
    index: Index,
    /// How long new entries are sized (None: all of them), from when the
    /// sizing starts (after every entry was listed and stat'ed).
    sizing: Option<Duration>,
    /// At most this many new entries are sized (the test hook
    /// `BAZEL_RS_CACHE_GC_SIZING_LIMIT`).
    sizing_limit: Option<usize>,
}

impl Context<'_> {
    /// The directory of an entry (what its size is the size of).
    fn entry_directory(&self, kind: Kind, name: &str) -> PathBuf {
        match kind {
            Kind::Action => self.cache.join("actions").join(name),
            Kind::Test => self.cache.join("tests").join(name),
            Kind::Download => self.store.join("downloads").join(name),
            Kind::Tree(tree) => self.store.join(tree.trees()).join(name),
            Kind::Blob => self.cache.join("cas").join(name),
        }
    }

    /// The file whose state stands for an entry's ([`Anchor`]).
    fn anchor_path(&self, kind: Kind, name: &str) -> PathBuf {
        match kind {
            Kind::Action => self.cache.join("actions").join(name).join("manifest.json"),
            Kind::Test => self.cache.join("tests").join(name).join("status.json"),
            Kind::Tree(tree) => self.store.join(tree.manifest(name)),
            Kind::Download | Kind::Blob => self.entry_directory(kind, name),
        }
    }

    fn stale(&self, metadata: &fs::Metadata) -> bool {
        metadata.mtime().max(metadata.ctime()) < self.stale
    }

    /// Abandoned temporaries among `directory`'s entries named by `pick`.
    fn temporaries(
        &self,
        directory: &Path,
        category: &'static str,
        pick: impl Fn(&str) -> bool,
        sweeps: &mut Vec<Sweep>,
    ) {
        for (name, _) in list(directory) {
            if !pick(&name) {
                continue;
            }
            let path = directory.join(&name);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| self.stale(&metadata)) {
                sweeps.push(Sweep {
                    path,
                    category,
                    slot: None,
                    also: None,
                    sibling_name: false,
                    guard: None,
                });
            }
        }
    }
}

fn dotted(name: &str) -> bool {
    name.starts_with('.')
}

fn scan(context: &Context<'_>) -> Scan {
    let cache = context.cache;
    let store = &context.store;
    let mut sweeps = Vec::new();
    let started = Instant::now();
    let mut phases = Vec::new();
    // (kind, name): paths are derived when needed.
    let mut entries: Vec<(Kind, String)> = Vec::new();
    // Action entries: `actions/<key>`, last used when its manifest was.
    let actions = cache.join("actions");
    for (name, _) in list(&actions) {
        if dotted(&name) {
            continue;
        }
        if hex64(&name) {
            entries.push((Kind::Action, name));
        }
    }
    context.temporaries(&actions, "temporaries", dotted, &mut sweeps);
    // Test results: `tests/<key>`, last used when its status was.
    let tests = cache.join("tests");
    for (name, _) in list(&tests) {
        if hex64(&name) {
            entries.push((Kind::Test, name));
        }
    }
    context.temporaries(&tests, "temporaries", dotted, &mut sweeps);
    context.temporaries(&tests.join("work"), "temporaries", |_| true, &mut sweeps);
    // Execution roots of actions and of module extensions.
    context.temporaries(&cache.join("work"), "temporaries", |_| true, &mut sweeps);
    context.temporaries(
        &store.join("modextwd"),
        "temporaries",
        |_| true,
        &mut sweeps,
    );
    context.temporaries(&super::directory(cache), "temporaries", dotted, &mut sweeps);
    // Downloads: `repositories/downloads/<algorithm>/<hex>`.
    let downloads = store.join("downloads");
    for (algorithm, _) in list(&downloads) {
        let directory = downloads.join(&algorithm);
        for (name, _) in list(&directory) {
            if !dotted(&name) {
                entries.push((Kind::Download, format!("{algorithm}/{name}")));
            }
        }
        context.temporaries(&directory, "temporaries", dotted, &mut sweeps);
    }
    // Repository trees and their manifests.
    for kind in TreeKind::ALL {
        let trees = store.join(kind.trees());
        let listed = list(&trees);
        let ids: HashSet<&str> = listed
            .iter()
            .filter(|(name, kind)| hex64(name) && kind.is_some_and(|kind| kind.is_dir()))
            .map(|(name, _)| name.as_str())
            .collect();
        for id in &ids {
            entries.push((Kind::Tree(kind), (*id).to_owned()));
        }
        context.temporaries(&trees, "temporaries", dotted, &mut sweeps);
        // Sibling names (docs/REPOSITORY_SIBLING_NAMES.md): links by
        // canonical name to a tree, bound by the executor. They keep
        // nothing alive; one whose tree is gone goes once old.
        for (name, kind) in &listed {
            if kind.is_some_and(|kind| kind.is_symlink()) && !hex64(name) && !dotted(name) {
                let path = trees.join(name);
                if fs::metadata(&path).is_err()
                    && fs::symlink_metadata(&path).is_ok_and(|metadata| context.stale(&metadata))
                {
                    sweeps.push(Sweep {
                        path,
                        category: "repositories",
                        slot: None,
                        also: None,
                        sibling_name: true,
                        guard: None,
                    });
                }
            }
        }
        // Manifests without their tree.
        let (manifests, suffix) = match kind {
            TreeKind::Direct => (store.join("direct/manifests"), ".json"),
            TreeKind::Git => (store.join("git/manifests"), ".json"),
            TreeKind::Registry | TreeKind::Builtin => (trees.clone(), ".json"),
        };
        let manifest_ids: Vec<(String, String)> = list(&manifests)
            .into_iter()
            .filter_map(|(name, _)| {
                let id = name.strip_suffix(suffix)?;
                hex64(id).then(|| (id.to_owned(), name.clone()))
            })
            .collect();
        for (id, name) in manifest_ids {
            if !ids.contains(id.as_str()) {
                let path = manifests.join(&name);
                if fs::symlink_metadata(&path).is_ok_and(|metadata| context.stale(&metadata)) {
                    sweeps.push(Sweep {
                        path,
                        category: "repositories",
                        slot: None,
                        also: None,
                        sibling_name: false,
                        guard: None,
                    });
                }
            }
        }
        if manifests != trees {
            context.temporaries(&manifests, "temporaries", dotted, &mut sweeps);
        }
    }
    phases.push(("list", started.elapsed()));
    let mut lap = Instant::now();
    // Stat every entry's anchor (in parallel, relative to its directory's
    // descriptor where there is one): its last use and state; its size
    // from the index. New entries are sized below.
    let open = |path: PathBuf| File::open(path).ok();
    let directories = (
        open(cache.join("actions")),
        open(cache.join("tests")),
        open(store.join("downloads")),
    );
    let stat_anchor = |kind: Kind, name: &str| -> std::io::Result<Meta> {
        let relative = match kind {
            Kind::Action => directories
                .0
                .as_ref()
                .map(|directory| (directory, format!("{name}/manifest.json"))),
            Kind::Test => directories
                .1
                .as_ref()
                .map(|directory| (directory, format!("{name}/status.json"))),
            Kind::Download => directories
                .2
                .as_ref()
                .map(|directory| (directory, name.to_owned())),
            _ => None,
        };
        match relative {
            Some((directory, relative)) => Meta::at(directory, &relative),
            None => rustix::fs::lstat(context.anchor_path(kind, name))
                .map(|stat| Meta::of(&stat))
                .map_err(Into::into),
        }
    };
    let items = Mutex::new(Vec::with_capacity(entries.len()));
    let orphans = Mutex::new(Vec::new());
    let index_records = Mutex::new(Vec::new());
    super::parallel(&entries, 16, |(kind, name)| {
        let anchor_metadata = match (*kind, stat_anchor(*kind, name)) {
            (_, Ok(metadata)) => metadata,
            (Kind::Tree(_) | Kind::Action | Kind::Test, Err(error))
                if error.kind() == ErrorKind::NotFound =>
            {
                // An entry without its manifest or status is never
                // trusted: an orphan once it is old.
                let directory = context.entry_directory(*kind, name);
                if fs::symlink_metadata(&directory).is_ok_and(|metadata| context.stale(&metadata)) {
                    orphans
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(Sweep {
                            path: directory,
                            category: kind.category(),
                            slot: None,
                            also: None,
                            sibling_name: false,
                            guard: None,
                        });
                }
                return;
            }
            (_, Err(_)) => return,
        };
        let mut last = anchor_metadata.last_use();
        if let Kind::Tree(tree) = *kind
            && let Ok(stamp) = fs::symlink_metadata(super::tree_stamp(cache, tree, name))
        {
            last = last.max(last_use(&stamp));
        }
        let anchor = Anchor::of(&anchor_metadata);
        let (size, refs, linked) = if *kind == Kind::Download {
            (Some(anchor_metadata.share()), Vec::new(), 0)
        } else if let Some(record) = context
            .index
            .get(kind.code(), name, anchor.ino, anchor.mtime)
        {
            index_records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(IndexRecord {
                    code: kind.code(),
                    name: name.clone(),
                    ino: anchor.ino,
                    mtime: anchor.mtime,
                    size: record.size,
                    refs: record.refs.clone(),
                    linked: record.linked,
                });
            (Some(record.size), record.refs.clone(), record.linked)
        } else {
            (None, Vec::new(), 0)
        };
        // Registry and builtin trees: the manifest beside the tree is part
        // of it (added when sized below).
        let manifest_share = match kind {
            Kind::Tree(TreeKind::Registry | TreeKind::Builtin) => anchor_metadata.share(),
            _ => 0,
        };
        items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Item {
                kind: *kind,
                name: name.clone(),
                last_use: last,
                size,
                anchor: Some(anchor),
                refs,
                links: 0,
                inode: (0, 0),
                mark: last,
                ctime: 0,
                linked,
                manifest_share,
            });
    });
    let mut items = items
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sweeps.extend(
        orphans
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let mut index = index_records
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    phases.push(("stat entries", lap.elapsed()));
    lap = Instant::now();
    // Blobs: `cas/<sha256>-<mode>[.<n>]`, last used when last linked (a
    // staging hardlinks it, which changes its ctime).
    let cas = cache.join("cas");
    let blobs: Vec<String> = list(&cas)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !dotted(name))
        .collect();
    context.temporaries(&cas, "temporaries", dotted, &mut sweeps);
    let cas_directory = open(cas.clone());
    let scanned = Mutex::new(Vec::with_capacity(blobs.len()));
    super::parallel(&blobs, 16, |name| {
        let stat = match &cas_directory {
            Some(directory) => Meta::at(directory, name),
            None => rustix::fs::lstat(cas.join(name))
                .map(|stat| Meta::of(&stat))
                .map_err(Into::into),
        };
        if let Ok(metadata) = stat
            && metadata.file
        {
            scanned
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Item {
                    kind: Kind::Blob,
                    name: name.clone(),
                    last_use: metadata.last_use().max(metadata.ctime),
                    size: Some(metadata.share()),
                    anchor: Some(Anchor::of(&metadata)),
                    refs: Vec::new(),
                    links: metadata.nlink,
                    inode: (metadata.dev, metadata.ino),
                    mark: metadata.last_use().max(metadata.ctime),
                    ctime: metadata.ctime_ns,
                    linked: 0,
                    manifest_share: 0,
                });
        }
    });
    items.extend(
        scanned
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    phases.push(("stat blobs", lap.elapsed()));
    lap = Instant::now();
    // Sizing: the unsized entries, least recently used first (the
    // budget's candidates first), for the sizing time of their own.
    let deadline = context.sizing.map(|sizing| Instant::now() + sizing);
    let mut pending_sizes: Vec<usize> = (0..items.len())
        .filter(|&index| items[index].size.is_none())
        .collect();
    // The order of the removal walks (with the name last: the same frontier
    // from run to run).
    pending_sizes.sort_by(|&a, &b| lru_key(&items[a]).cmp(&lru_key(&items[b])));
    if let Some(limit) = context.sizing_limit {
        pending_sizes.truncate(limit);
    }
    let measured = Mutex::new(Vec::new());
    super::parallel(&pending_sizes, 16, |&index| {
        if deadline.is_some_and(|deadline| Instant::now() > deadline) {
            return;
        }
        let item = &items[index];
        let directory = context.entry_directory(item.kind, &item.name);
        // An entry started is sized whole: one whose walk takes longer than
        // the sizing time would otherwise never be sized.
        let Some((size, linked)) = disk_usage(&directory, None) else {
            return;
        };
        let size = size + item.manifest_share;
        // Only entries' outputs are linked into the CAS.
        let linked = match item.kind {
            Kind::Action | Kind::Test => linked,
            _ => 0,
        };
        let refs = if item.kind == Kind::Tree(TreeKind::Direct) {
            manifest_refs(&context.anchor_path(item.kind, &item.name))
        } else {
            Vec::new()
        };
        measured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((index, size, linked, refs));
    });
    for (position, size, linked, refs) in measured
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        let item = &mut items[position];
        if let Some(anchor) = item.anchor {
            index.push(IndexRecord {
                code: item.kind.code(),
                name: item.name.clone(),
                ino: anchor.ino,
                mtime: anchor.mtime,
                size,
                refs: refs.clone(),
                linked,
            });
        }
        item.size = Some(size);
        item.linked = linked;
        item.refs = refs;
    }
    phases.push(("sizing", lap.elapsed()));
    lap = Instant::now();
    // Last-use stamps of trees that are gone (removed by hand, or by a
    // collection killed before it removed the stamp).
    let present: HashSet<String> = items
        .iter()
        .filter_map(|item| match item.kind {
            Kind::Tree(kind) => Some(format!("{}-{}", kind.name(), item.name)),
            _ => None,
        })
        .collect();
    let used = super::directory(cache).join(super::USED);
    for (name, _) in list(&used) {
        if !present.contains(&name) {
            let path = used.join(&name);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| context.stale(&metadata)) {
                sweeps.push(Sweep {
                    path,
                    category: "repositories",
                    slot: None,
                    also: None,
                    sibling_name: false,
                    guard: None,
                });
            }
        }
    }
    // Specification pointers: which direct trees are referenced.
    let trees: HashSet<String> = items
        .iter()
        .filter(|item| item.kind == Kind::Tree(TreeKind::Direct))
        .map(|item| item.name.clone())
        .collect();
    let specs = store.join("direct/specs");
    let pointer_names: Vec<String> = list(&specs)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !dotted(name))
        .collect();
    context.temporaries(&specs, "temporaries", dotted, &mut sweeps);
    let named = Mutex::new(Vec::with_capacity(pointer_names.len()));
    super::parallel(&pointer_names, 16, |name| {
        let path = specs.join(name);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return;
        };
        let (ino, mtime) = (metadata.ino(), mtime_ns(&metadata));
        let identity = match context.index.get(CODE_POINTER, name, ino, mtime) {
            Some(record) => record.refs.first().cloned(),
            None => pointer_identity(&path),
        };
        named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                name.clone(),
                path,
                ino,
                mtime,
                identity,
                context.stale(&metadata),
            ));
    });
    let mut pointers: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (name, path, ino, mtime, identity, stale) in named
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        match identity {
            Some(identity) if trees.contains(&identity) => {
                index.push(IndexRecord {
                    code: CODE_POINTER,
                    name,
                    ino,
                    mtime,
                    size: 0,
                    refs: vec![identity.clone()],
                    linked: 0,
                });
                pointers.entry(identity).or_default().push(path);
            }
            // A pointer to no tree (or unreadable): dangling once old.
            _ if stale => sweeps.push(Sweep {
                path,
                category: "repositories",
                slot: None,
                also: None,
                sibling_name: false,
                guard: None,
            }),
            _ => {}
        }
    }
    // Slots: links to trees, and mutable directories with their markers.
    let slots = store.join("external");
    let markers_directory = store.join("direct/slots");
    let mut markers: HashMap<String, (String, String)> = HashMap::new();
    for (slug, _) in list(&markers_directory) {
        let path = markers_directory.join(&slug);
        if let Some((identity, canonical)) = read_marker(&path) {
            let name = crate::repository_slots::slot_name(&canonical).into_owned();
            markers.insert(name, (identity, canonical));
        }
    }
    let mut links: HashMap<String, Vec<String>> = HashMap::new();
    let mut mutable: HashMap<String, Vec<(String, PathBuf, u64)>> = HashMap::new();
    for (name, file_type) in list(&slots) {
        let path = slots.join(&name);
        let Some(file_type) = file_type else {
            continue;
        };
        if dotted(&name) {
            if fs::symlink_metadata(&path).is_ok_and(|metadata| context.stale(&metadata)) {
                sweeps.push(Sweep {
                    path,
                    category: "temporaries",
                    slot: None,
                    also: None,
                    sibling_name: false,
                    guard: None,
                });
            }
            continue;
        }
        if file_type.is_symlink() {
            let target = fs::read_link(&path).ok();
            let identity = target.as_deref().and_then(|target| {
                let id = target
                    .strip_prefix("../direct/trees")
                    .ok()?
                    .to_str()?
                    .to_owned();
                hex64(&id).then_some(id)
            });
            // The `bazel_tools` slot links the embedded tools tree
            // (crate::repository::RepositorySet::bind_builtin_tools_slot):
            // kept while that tree is; a dangling one is swept below.
            let builtin = target.as_deref().is_some_and(|target| {
                target
                    .strip_prefix("../builtins/trees")
                    .ok()
                    .and_then(Path::to_str)
                    .is_some_and(hex64)
                    && fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir())
            });
            match identity {
                Some(identity) if trees.contains(&identity) => {
                    links.entry(identity).or_default().push(name);
                }
                _ if builtin => {}
                _ => sweeps.push(Sweep {
                    path,
                    category: "repositories",
                    slot: Some(name),
                    also: None,
                    sibling_name: false,
                    guard: None,
                }),
            }
        } else if file_type.is_dir() {
            match markers.get(&name) {
                Some((identity, canonical)) if trees.contains(identity) => {
                    let marker = markers_directory.join(crate::repository_slots::slug(canonical));
                    let size = fs::symlink_metadata(&marker)
                        .ok()
                        .and_then(|metadata| {
                            let (ino, mtime) = (metadata.ino(), mtime_ns(&metadata));
                            // Sized whole whatever the sizing time: slots are
                            // few, each sized once and then indexed (an
                            // unsized one would leave its tree unsized and
                            // cut the budget's walks for many runs).
                            let size = match context.index.get(CODE_SLOT, &name, ino, mtime) {
                                Some(record) => Some(record.size),
                                None => disk_size(&path, None),
                            }?;
                            index.push(IndexRecord {
                                code: CODE_SLOT,
                                name: name.clone(),
                                ino,
                                mtime,
                                size,
                                refs: Vec::new(),
                                linked: 0,
                            });
                            Some(size)
                        })
                        .unwrap_or(0);
                    mutable.entry(identity.clone()).or_default().push((
                        canonical.clone(),
                        marker,
                        size,
                    ));
                }
                // A directory without a complete marker of an existing
                // tree: an interrupted writer's, or its tree is gone.
                _ => {
                    if fs::symlink_metadata(&path).is_ok_and(|metadata| context.stale(&metadata)) {
                        sweeps.push(Sweep {
                            path,
                            category: "repositories",
                            slot: Some(name),
                            also: None,
                            sibling_name: false,
                            guard: None,
                        });
                    }
                }
            }
        }
    }
    // The state of deleted worktrees.
    let records = super::directory(cache).join(super::WORKSPACES);
    let states = cache.join(crate::worktree::WORKTREES);
    let state_names: HashSet<String> = list(&states)
        .into_iter()
        .filter(|(_, file_type)| file_type.is_some_and(|file_type| file_type.is_dir()))
        .map(|(name, _)| name)
        .collect();
    for (name, _) in list(&records) {
        if dotted(&name) {
            continue;
        }
        let record = records.join(&name);
        if !state_names.contains(&name) {
            sweeps.push(Sweep {
                path: record,
                category: "worktrees",
                slot: None,
                also: None,
                sibling_name: false,
                guard: None,
            });
            continue;
        }
        let Ok(bytes) = fs::read(&record) else {
            continue;
        };
        let workspace = PathBuf::from(std::ffi::OsString::from(
            String::from_utf8_lossy(bytes.strip_suffix(b"\n").unwrap_or(&bytes)).into_owned(),
        ));
        let gone = workspace.is_absolute()
            && matches!(fs::symlink_metadata(&workspace), Err(error) if error.kind() == ErrorKind::NotFound);
        if !gone {
            continue;
        }
        // Gone: at once when its parent directory is still there (the
        // checkout was removed), else when the state is old (an unmounted
        // file system comes back).
        let parent_there = workspace.parent().is_some_and(Path::is_dir);
        let old = fs::symlink_metadata(&record)
            .is_ok_and(|metadata| context.max_age_passed(last_use(&metadata)));
        if parent_there || old {
            let state = states.join(&name);
            sweeps.push(Sweep {
                guard: Some(Guard {
                    lock: state.join(crate::output_base::LOCK_NAME),
                    gone: workspace,
                    inside: true,
                }),
                path: state,
                category: "worktrees",
                slot: None,
                also: Some(record),
                sibling_name: false,
            });
        }
    }
    // Orphaned `affected` worktrees: `affected-worktrees/<id>/checkout`
    // (and `checkout-head`) whose repository is gone (its `.git` file names
    // a git directory that no longer exists). Their state follows as the
    // state of a deleted worktree.
    let affected = cache.join("affected-worktrees");
    for (id, file_type) in list(&affected) {
        if !file_type.is_some_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let directory = affected.join(&id);
        for name in ["checkout", "checkout-head"] {
            let checkout = directory.join(name);
            if let Some(common) = orphaned_checkout(&checkout) {
                sweeps.push(Sweep {
                    path: checkout,
                    category: "worktrees",
                    slot: None,
                    also: None,
                    sibling_name: false,
                    guard: Some(Guard {
                        lock: directory.join("checkout.lock"),
                        gone: common,
                        inside: false,
                    }),
                });
            }
        }
    }
    // A state directory without a record (written by binaries before the
    // collector, or an explicit output base nobody recorded) is never
    // removed: only a recorded workspace that is gone makes a state garbage.
    phases.push(("scan the rest", lap.elapsed()));
    Scan {
        items,
        sweeps,
        pointers,
        links,
        mutable,
        index,
        phases,
    }
}

/// The git directory of linked worktree `checkout` when it is gone (the
/// worktree is an orphan): its `.git` file reads `gitdir: <common>/worktrees/<name>`
/// and neither that nor `<common>` exists. None when `checkout` is no such
/// worktree, or its repository still exists.
fn orphaned_checkout(checkout: &Path) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(checkout.join(".git")).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let text = fs::read_to_string(checkout.join(".git")).ok()?;
    let gitdir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if gitdir.is_empty() {
        return None;
    }
    let gitdir = checkout.join(gitdir);
    let common = gitdir.parent()?.parent()?.to_path_buf();
    let missing = |path: &Path| matches!(fs::symlink_metadata(path), Err(error) if error.kind() == ErrorKind::NotFound);
    (missing(&gitdir) && missing(&common)).then_some(common)
}

impl Context<'_> {
    /// Whether a state last used at `last` is older than the general age
    /// limit (60 days when there is none).
    fn max_age_passed(&self, last: i64) -> bool {
        let age = i64::try_from(super::DEFAULT_MAX_AGE.as_secs()).unwrap_or(i64::MAX);
        last < self.now.saturating_sub(age)
    }
}

fn seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

/// How a collection holds the cache.
pub enum Access {
    /// The cache lock exclusively (None: the cache could not be locked;
    /// then only a dry run is honest, and the collection runs as one).
    Exclusive(Option<File>),
    /// The cache lock shared and `gc/collector` exclusively: other commands
    /// use the cache ([`collect_shared`]).
    Shared { lock: File, collector: File },
}

impl Access {
    fn shared(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }
}

impl Drop for Access {
    /// The locks are unlocked explicitly (crate::file_lock).
    fn drop(&mut self) {
        match self {
            Self::Exclusive(Some(lock)) => {
                let _ = fs2::FileExt::unlock(lock);
            }
            Self::Exclusive(None) => {}
            Self::Shared { lock, collector } => {
                let _ = fs2::FileExt::unlock(collector);
                let _ = fs2::FileExt::unlock(lock);
            }
        }
    }
}

/// Collect `cache` under `policy`. `lock` is the exclusive cache lock (None:
/// the cache could not be locked; then only a dry run is honest, and the
/// collection runs anyway as one). Released before the trash is emptied.
pub fn collect(cache: &Path, policy: &Policy, mode: Mode, lock: Option<File>) -> Report {
    collect_at(
        cache,
        policy,
        mode,
        Access::Exclusive(lock),
        None,
        now_secs(),
    )
}

/// What the command that collects at its end used: never removed by that
/// collection (the build's outputs are what its user reads next).
#[derive(Clone, Debug, Default)]
pub struct Own {
    /// When the command registered: entries it published, blobs it linked
    /// and, under pressure, entries it hit have a later mark.
    pub start: i64,
    /// The action and test keys it hit while marks were coarse (the first
    /// 16 hex digits).
    pub keys: HashSet<u64>,
}

impl Own {
    fn protects(&self, item: &Item) -> bool {
        match item.kind {
            Kind::Action | Kind::Test => {
                item.mark >= self.start
                    || key_prefix(&item.name).is_some_and(|key| self.keys.contains(&key))
            }
            Kind::Blob | Kind::Download => item.mark >= self.start,
            Kind::Tree(_) => false,
        }
    }
}

/// The first 16 hex digits of an action or test key.
pub fn key_prefix(key: &str) -> Option<u64> {
    u64::from_str_radix(key.get(..16)?, 16).ok()
}

/// The automatic collection at the end of a command under the exclusive
/// lock: what the command used stays (`own`).
pub fn collect_automatic(cache: &Path, policy: &Policy, lock: File, own: &Own) -> Report {
    collect_at(
        cache,
        policy,
        Mode::Automatic,
        Access::Exclusive(Some(lock)),
        Some(own),
        now_secs(),
    )
}

/// An automatic collection while other commands use `cache` (`lock`: the
/// cache lock held shared; `collector`: `gc/collector` held exclusively).
/// Only what no live command can be using goes: action entries and test
/// results whose mark is older than every live command's start minus its
/// resolution, unlinked blobs whose ctime is older than every live
/// command's start, and the state of deleted worktrees under its own lock
/// (docs/CACHE_GC.md, the use protocol).
pub fn collect_shared(
    cache: &Path,
    policy: &Policy,
    lock: File,
    collector: File,
    own: &Own,
) -> Report {
    collect_at(
        cache,
        policy,
        Mode::Automatic,
        Access::Shared { lock, collector },
        Some(own),
        now_secs(),
    )
}

/// The marks below which no live command can be using an entry (action,
/// test) or a blob.
#[derive(Clone, Copy, Debug)]
struct Cutoffs {
    entries: i64,
    blobs: i64,
}

impl Cutoffs {
    const NONE: Self = Self {
        entries: i64::MAX,
        blobs: i64::MAX,
    };

    /// Every mark compared is the file system's clock, every start this
    /// host's: a few minutes of slack for clocks that differ (a network
    /// file system).
    const SLACK: i64 = 300;

    fn of(live: &[super::Live]) -> Self {
        Self {
            entries: live
                .iter()
                .map(|command| command.start.saturating_sub(command.resolution))
                .min()
                .map_or(i64::MAX, |cutoff| cutoff.saturating_sub(Self::SLACK)),
            blobs: live
                .iter()
                .map(|command| command.start)
                .min()
                .map_or(i64::MAX, |cutoff| cutoff.saturating_sub(Self::SLACK)),
        }
    }

    /// Whether a live command may be using `item` by its scanned mark.
    fn protects(&self, item: &Item) -> bool {
        match item.kind {
            Kind::Blob => item.mark >= self.blobs,
            _ => item.mark >= self.entries,
        }
    }
}

/// The kinds a concurrent collection removes.
fn concurrent_kind(kind: Kind) -> bool {
    matches!(kind, Kind::Action | Kind::Test | Kind::Blob)
}

/// The orphan records (`gc/orphans`): (device, inode) -> (ctime ns, the
/// last use the scan saw before the blob's entry went).
type Orphans = HashMap<(u64, u64), (i64, i64)>;

fn read_orphans(path: &Path) -> Orphans {
    let Ok(text) = fs::read_to_string(path) else {
        return Orphans::new();
    };
    let mut lines = text.lines();
    if lines.next() != Some("bazel-rs gc orphans 1") {
        return Orphans::new();
    }
    lines
        .filter_map(|line| {
            let mut fields = line.split(' ').map(str::parse::<i64>);
            let mut next = || fields.next()?.ok();
            let (dev, ino, ctime, last) = (next()?, next()?, next()?, next()?);
            Some((
                (u64::try_from(dev).ok()?, u64::try_from(ino).ok()?),
                (ctime, last),
            ))
        })
        .collect()
}

fn write_orphans(path: &Path, orphans: &Orphans) {
    if orphans.is_empty() {
        let _ = fs::remove_file(path);
        return;
    }
    let mut text = String::from("bazel-rs gc orphans 1\n");
    for ((dev, ino), (ctime, last)) in orphans {
        text.push_str(&format!("{dev} {ino} {ctime} {last}\n"));
    }
    let temporary = path.with_file_name(format!(".tmp-orphans-{}", std::process::id()));
    if fs::write(&temporary, text).is_err() || fs::rename(&temporary, path).is_err() {
        let _ = fs::remove_file(&temporary);
    }
}

/// The crash test hook: `BAZEL_RS_CACHE_GC_ABORT_AFTER=<n>` kills the
/// process (SIGKILL: no unwinding, no core) at the `n`th removal step
/// (tests/cache_gc.rs: a killed collection leaves a consistent cache).
fn step() {
    static LIMIT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    static STEPS: AtomicU64 = AtomicU64::new(0);
    let limit = LIMIT.get_or_init(|| {
        std::env::var("BAZEL_RS_CACHE_GC_ABORT_AFTER")
            .ok()
            .and_then(|value| value.parse().ok())
    });
    if let Some(limit) = limit
        && STEPS.fetch_add(1, Ordering::Relaxed) + 1 >= *limit
    {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
        std::process::abort();
    }
}

/// The order of sizing and of the budget's walks: least recently used
/// first, then by kind and name (a total order: the same frontier from run
/// to run).
fn lru_key(item: &Item) -> (i64, Kind, &str) {
    (item.last_use, item.kind, item.name.as_str())
}

/// What the cache's file system has free for it: `statvfs` of the cache
/// root (0 when it fails); the test hook `BAZEL_RS_CACHE_GC_AVAILABLE=<bytes>`
/// replaces it.
fn available_space(cache: &Path) -> u64 {
    #[cfg(test)]
    if let Some(available) = tests::AVAILABLE.with(std::cell::Cell::get) {
        return available;
    }
    if let Some(available) = std::env::var("BAZEL_RS_CACHE_GC_AVAILABLE")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return available;
    }
    rustix::fs::statvfs(cache)
        .map(|stat| stat.f_bavail.saturating_mul(stat.f_frsize))
        .unwrap_or(0)
}

/// The automatic budget's floor (10 GiB); the test hook
/// `BAZEL_RS_CACHE_GC_BUDGET_FLOOR=<bytes>` replaces it.
fn budget_floor() -> u64 {
    #[cfg(test)]
    if let Some(floor) = tests::BUDGET_FLOOR.with(std::cell::Cell::get) {
        return floor;
    }
    std::env::var("BAZEL_RS_CACHE_GC_BUDGET_FLOOR")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(super::BUDGET_FLOOR)
}

/// How long an automatic collection sizes new entries.
fn sizing_time() -> Duration {
    #[cfg(test)]
    if let Some(time) = tests::SIZING_TIME.with(std::cell::Cell::get) {
        return time;
    }
    AUTOMATIC_SIZING
}

/// The test hook `BAZEL_RS_CACHE_GC_SIZING_LIMIT=<n>`: an automatic
/// collection sizes at most `n` new entries.
fn sizing_limit() -> Option<usize> {
    #[cfg(test)]
    if let Some(limit) = tests::SIZING_LIMIT.with(std::cell::Cell::get) {
        return Some(limit);
    }
    std::env::var("BAZEL_RS_CACHE_GC_SIZING_LIMIT")
        .ok()
        .and_then(|limit| limit.parse().ok())
}

/// [`collect`] as if it were `now` (seconds since the epoch).
#[allow(clippy::too_many_lines)]
fn collect_at(
    cache: &Path,
    policy: &Policy,
    mode: Mode,
    access: Access,
    own: Option<&Own>,
    now: i64,
) -> Report {
    let started = Instant::now();
    let shared = access.shared();
    let dry_run = matches!(mode, Mode::Explicit { dry_run: true })
        || matches!(access, Access::Exclusive(None));
    let automatic = mode == Mode::Automatic;
    let gc = super::directory(cache);
    let _ = fs::create_dir_all(&gc);
    // Registrations of commands that ended without unregistering (under
    // the admission lock: never one being written).
    if !shared
        && !dry_run
        && let Ok(admission) = super::open_lock_file(&gc.join(super::ADMISSION))
        && fs2::FileExt::try_lock_exclusive(&admission).is_ok()
    {
        let _admission = Held::new(admission);
        super::live_commands(cache, super::Listing::Exclusive);
    }
    // What a killed or bounded collection left in the trash goes first (no
    // path names it: also while others use the cache).
    let left_orphans = if dry_run {
        HashSet::new()
    } else {
        empty_trash(
            &gc.join(super::TRASH),
            automatic.then(|| Instant::now() + AUTOMATIC_TRASH / 2),
        )
        .1
    };
    let context = Context {
        cache,
        store: cache.join("repositories"),
        now,
        stale: now.saturating_sub(seconds(STALE_TEMPORARY)),
        index: Index::read(&gc.join(INDEX)),
        sizing: automatic.then(sizing_time),
        sizing_limit: automatic.then(sizing_limit).flatten(),
    };
    let mut report = Report {
        dry_run,
        ..Report::default()
    };
    let mut phase = Instant::now();
    let mut lap = |report: &mut Report, name: &'static str| {
        report.phases.push((name, phase.elapsed()));
        phase = Instant::now();
    };
    report.phases.push(("trash and index", started.elapsed()));
    let scanned = Instant::now();
    let scan = scan(&context);
    let scan_time = scanned.elapsed();
    lap(&mut report, "scan");
    let Scan {
        mut items,
        sweeps,
        pointers,
        links,
        mutable,
        index,
        phases: scan_phases,
    } = scan;
    // The scan's parts, after it.
    report.phases.extend(scan_phases);
    // Blobs whose last other link was an entry an earlier collection
    // removed: their last use went with those entries (emptying the trash
    // just changed their ctime). Left in the trash: unused; recorded by a
    // concurrent collection: the use its scan saw.
    let orphans_path = gc.join(super::ORPHANS);
    let recorded = read_orphans(&orphans_path);
    for item in &mut items {
        if item.kind != Kind::Blob || item.links != 1 {
            continue;
        }
        if left_orphans.contains(&item.inode) {
            item.last_use = 0;
        } else if let Some((ctime, last)) = recorded.get(&item.inode)
            && *ctime == item.ctime
        {
            item.last_use = *last;
        }
    }
    // Sizes: the trees' units include their mutable slots.
    let unit_size = |item: &Item| -> Option<u64> {
        let slots: u64 = if item.kind == Kind::Tree(TreeKind::Direct) {
            mutable
                .get(&item.name)
                .map(|slots| slots.iter().map(|(_, _, size)| size).sum())
                .unwrap_or(0)
        } else {
            0
        };
        item.size.map(|size| size + slots)
    };
    let sized = items.iter().all(|item| item.size.is_some());
    report.sized = sized;
    if !sized {
        let sizable = items
            .iter()
            .filter(|item| matches!(item.kind, Kind::Action | Kind::Test | Kind::Tree(_)));
        let (done, all) = sizable.fold((0, 0), |(done, all), item| {
            (done + u64::from(item.size.is_some()), all + 1)
        });
        report.sizing = Some((done, all));
    }
    for item in &items {
        report.count(item.kind.category(), unit_size(item).unwrap_or(0));
    }
    let total: u64 = items.iter().filter_map(&unit_size).sum();
    // What a concurrent collection may remove, and what the live commands
    // protect now (checked again before every batch).
    let cutoffs = if shared {
        let live = super::live_commands(cache, super::Listing::Peek);
        report.concurrent = Some(live.len());
        Cutoffs::of(&live)
    } else {
        Cutoffs::NONE
    };
    let removable = |item: &Item| -> bool {
        !(item.kind == Kind::Blob && item.links > 1)
            && !own.is_some_and(|own| own.protects(item))
            && (!shared || (concurrent_kind(item.kind) && !cutoffs.protects(item)))
    };
    // Decide.
    let recent_cutoff = now.saturating_sub(seconds(policy.recent));
    let age_cutoff = |kind: Kind| -> Option<i64> {
        let age = match kind {
            Kind::Tree(_) => policy.repo_max_age,
            _ => policy.max_age,
        }?;
        Some(now.saturating_sub(seconds(age)))
    };
    let mut victims: Vec<bool> = items
        .iter()
        .map(|item| {
            // Blobs an entry still links are never removed (that frees
            // nothing).
            removable(item) && age_cutoff(item.kind).is_some_and(|cutoff| item.last_use < cutoff)
        })
        .collect();
    // Unreferenced direct trees (superseded publications: no pointer, slot
    // or marker names them) unused for the recent window.
    if !shared {
        for (index, item) in items.iter().enumerate() {
            if item.kind == Kind::Tree(TreeKind::Direct)
                && !pointers.contains_key(&item.name)
                && !links.contains_key(&item.name)
                && !mutable.contains_key(&item.name)
                && item.last_use < recent_cutoff
            {
                victims[index] = true;
            }
        }
    }
    // The size budget, least recently used first; the hard ceiling above
    // which entries inside the window go too, and down to what (`target`).
    let (budget, ceiling, target) = match policy.budget {
        Budget::Off => (None, None, None),
        // A size the user chose: ceiling twice it, trimmed down to it.
        Budget::Bytes(bytes) => (
            Some(bytes),
            Some(bytes.saturating_mul(super::CEILING_FACTOR)),
            Some(bytes),
        ),
        // While sizing is unfinished the cache's size is unknown: the
        // budget is the cap, which no automatic budget exceeds
        // (docs/CACHE_GC.md, "Huge caches"; the file system's used space
        // is no bound under compression, reflinks or stores on other file
        // systems), and there is no in-window ceiling (it needs an upper
        // bound of the size: "The free-space ceiling").
        Budget::Auto if !sized => (Some(super::BUDGET_CAP), None, None),
        // The free-space ceiling: a capacity, trimmed down to itself.
        Budget::Auto => {
            let (budget, ceiling) =
                super::automatic_limits(available_space(cache), total, budget_floor());
            (Some(budget), Some(ceiling), Some(ceiling))
        }
    };
    // Unfinished sizing: the budget and the ceiling apply to the sizes known
    // (unsized entries count 0 and are never taken by them), which removes
    // a subset of what a complete collection would.
    report.budget = budget;
    report.sizing_over = budget.filter(|budget| !sized && total > *budget);
    report.ceiling = ceiling;
    report.ceiling_once_sized = policy.budget == Budget::Auto && !sized;
    let mut remaining: u64 = items
        .iter()
        .zip(&victims)
        .filter(|(_, victim)| !**victim)
        .filter_map(|(item, _)| unit_size(item))
        .sum();
    // Removing an entry also frees the CAS links of its outputs (the blobs
    // nothing links then go after the trash is emptied): what the budget
    // counts as freed, so that it does not remove twice what it needs.
    let freeable = |item: &Item| unit_size(item).unwrap_or(0) + item.linked;
    let mut linked_removed: u64 = items
        .iter()
        .zip(&victims)
        .filter(|(_, victim)| **victim)
        .map(|(item, _)| item.linked)
        .sum();
    remaining = remaining.saturating_sub(linked_removed);
    // Within the window (the ceiling) trees stay: removing the toolchains
    // and sources of what was just built breaks the programs and tools
    // that use them through `bazel-bin` and `external/` links, and they
    // are few.
    // The candidates in the complete collection's order, unsized ones
    // included: a walk stops at the first unsized candidate (`cut`), so
    // that what it removes is a prefix of that order (docs/CACHE_GC.md,
    // "Huge caches").
    let lru = |victims: &[bool], within_window: bool| -> Vec<usize> {
        let mut order: Vec<usize> = (0..items.len())
            .filter(|&index| {
                let item = &items[index];
                !victims[index]
                    && (item.last_use < recent_cutoff
                        || (within_window && !matches!(item.kind, Kind::Tree(_))))
                    && removable(item)
            })
            .collect();
        order.sort_by(|&a, &b| lru_key(&items[a]).cmp(&lru_key(&items[b])));
        order
    };
    // The known remainder is at most the true one only when no unsized
    // entry went by age (an action's or test's unsized outputs have CAS
    // halves among the known sizes, which the complete collection would
    // free with it).
    let mut exact = !items.iter().zip(&victims).any(|(item, victim)| {
        *victim && item.size.is_none() && matches!(item.kind, Kind::Action | Kind::Test)
    });
    let walk = |victims: &mut Vec<bool>,
                remaining: &mut u64,
                linked_removed: &mut u64,
                budget: u64,
                within_window: bool|
     -> bool {
        for index in lru(victims, within_window) {
            if *remaining <= budget {
                break;
            }
            if items[index].size.is_none() {
                return true;
            }
            victims[index] = true;
            *remaining = remaining.saturating_sub(freeable(&items[index]));
            *linked_removed += items[index].linked;
        }
        false
    };
    // An inexact run (an unsized action or test went by age) runs no
    // budget walk at all: its known remainder can exceed the true one.
    if exact
        && let Some(budget) = report.budget
        && remaining > budget
        && walk(
            &mut victims,
            &mut remaining,
            &mut linked_removed,
            budget,
            false,
        )
    {
        exact = false;
    }
    report.cut = !exact;
    // An in-window trim is within reach (more than half the ceiling after
    // the soft pass): commands mark at command resolution (known only when
    // exact with a known ceiling; cleared only by a complete collection).
    let pressure =
        exact && ceiling.is_some_and(|ceiling| remaining > ceiling / super::CEILING_FACTOR);
    // The hard ceiling: least recently used first within the window too,
    // down to the target (S for an explicit size, the ceiling itself for
    // the automatic one), never what a live command may be using; only
    // after an exact soft pass (then the complete collection is above the
    // ceiling too). A trim the last collection's time or sizing cut short
    // goes on down to the target (only an explicit size's target is below
    // its ceiling, so only it leaves `trimming`).
    let trimming = super::read_stamp(cache).is_some_and(|stamp| stamp.trimming);
    let mut ceiling_cut = false;
    let mut window_target = None;
    if exact
        && let (Some(ceiling), Some(target)) = (ceiling, target)
        && (remaining > ceiling || (trimming && remaining > target))
    {
        report.over_ceiling = true;
        report.trim_continued = remaining <= ceiling;
        window_target = Some(target);
        ceiling_cut = walk(
            &mut victims,
            &mut remaining,
            &mut linked_removed,
            target,
            true,
        );
        // Still above it with nothing more to take (and no cut): what is
        // left is in use (trees inside the window, this command's entries,
        // what live commands may use). Said, not hidden.
        if !ceiling_cut && remaining > ceiling {
            report.in_use_over = Some(remaining);
        }
    }

    // Kept direct trees keep the trees their bytes name; an unsized one's
    // are read now, when some tree is to go.
    if items
        .iter()
        .zip(&victims)
        .any(|(item, victim)| *victim && matches!(item.kind, Kind::Tree(_)))
    {
        for (item, victim) in items.iter_mut().zip(&victims) {
            if !*victim && item.refs_unread() {
                item.refs = manifest_refs(&context.anchor_path(item.kind, &item.name));
            }
        }
    }
    // Kept direct trees keep the trees their bytes name.
    let by_name: HashMap<(Kind, &str), usize> = items
        .iter()
        .enumerate()
        .map(|(index, item)| ((item.kind, item.name.as_str()), index))
        .collect();
    let mut pending: Vec<usize> = (0..items.len())
        .filter(|&index| !victims[index] && !items[index].refs.is_empty())
        .collect();
    while let Some(index) = pending.pop() {
        for reference in &items[index].refs {
            let target = TreeKind::ALL.into_iter().find_map(|kind| {
                let id = reference.strip_prefix(kind.trees())?.strip_prefix('/')?;
                by_name.get(&(Kind::Tree(kind), id)).copied()
            });
            if let Some(target) = target
                && victims[target]
            {
                victims[target] = false;
                remaining = remaining.saturating_add(unit_size(&items[target]).unwrap_or(0));
                pending.push(target);
            }
        }
    }
    lap(&mut report, "decide");
    // Remove.
    // Removal (and emptying the trash after it) for as long as the scan
    // took, between 1 and 5 s: on a huge cache the overhead per removed
    // entry stays bounded, and the trash keeps pace with the renames.
    let removal_time = AUTOMATIC_REMOVAL.max(scan_time.min(AUTOMATIC_REMOVAL_MAX));
    let removal_deadline = automatic.then(|| Instant::now() + removal_time);
    let mut removed_names: HashSet<(Kind, String)> = HashSet::new();
    let busy = AtomicU64::new(0);
    let trash = Trash::new(&gc);
    for sweep in &sweeps {
        // A concurrent collection removes no temporaries, pointers or slots.
        if shared && sweep.guard.is_none() && sweep.category != "worktrees" {
            continue;
        }
        if shared && sweep.guard.as_ref().is_some_and(|guard| guard.inside) && emptied(sweep) {
            continue;
        }
        let bytes = disk_size(&sweep.path, None).unwrap_or(0);
        report.count(sweep.category, bytes);
        if dry_run || remove_sweep(&context, sweep, &trash, shared) {
            report.deleted(sweep.category, bytes);
        }
    }
    // Entries before blobs: removing an entry can leave its blob
    // unlinked.
    let mut order: Vec<usize> = (0..items.len()).filter(|&index| victims[index]).collect();
    order.sort_by_key(|&index| items[index].kind == Kind::Blob);
    let mut removed_any = |report: &mut Report, item: &Item| {
        report.deleted(item.kind.category(), unit_size(item).unwrap_or(0));
        if !dry_run {
            removed_names.insert((item.kind, item.name.clone()));
        }
    };
    let mut position = 0;
    let mut kept = 0u64;
    let mut kept_linked = 0u64;
    if !shared && !dry_run {
        // Under the exclusive lock: trees one at a time (their slots'
        // writer locks), then the other entries on up to 8 threads (each
        // removal is its own rename or unlink; a huge cache removes tens of
        // thousands per second this way).
        let outcomes = Mutex::new(Vec::with_capacity(order.len()));
        let out_of_time = std::sync::atomic::AtomicBool::new(false);
        let attempt = |index: usize| {
            if removal_deadline.is_some_and(|deadline| Instant::now() > deadline) {
                out_of_time.store(true, Ordering::Relaxed);
                return;
            }
            let removed = remove_item(
                &context,
                &items[index],
                &trash,
                &pointers,
                &links,
                &mutable,
                &busy,
            );
            outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((index, removed));
        };
        let (trees, others): (Vec<usize>, Vec<usize>) = order
            .iter()
            .partition(|&&index| matches!(items[index].kind, Kind::Tree(_)));
        for index in trees {
            attempt(index);
        }
        super::parallel(&others, 8, |&index| attempt(index));
        let mut attempted = vec![false; items.len()];
        for (index, removed) in outcomes
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            attempted[index] = true;
            if removed {
                removed_any(&mut report, &items[index]);
            } else {
                kept += unit_size(&items[index]).unwrap_or(0);
                kept_linked += items[index].linked;
            }
        }
        if out_of_time.load(Ordering::Relaxed) {
            report.stopped = Some("time is up (the next command continues)");
        }
        // What was not attempted (out of time) stays.
        for item in order
            .iter()
            .filter(|&&index| !attempted[index])
            .map(|&index| &items[index])
        {
            kept += unit_size(item).unwrap_or(0);
            kept_linked += item.linked;
        }
        order.clear();
    }
    while position < order.len() {
        if removal_deadline.is_some_and(|deadline| Instant::now() > deadline) {
            report.stopped = Some("time is up (the next command continues)");
            break;
        }
        if dry_run {
            removed_any(&mut report, &items[order[position]]);
            position += 1;
            continue;
        }

        // A batch under the admission lock: no command registers meanwhile,
        // so the live commands listed now are all that can use an entry.
        let Ok(admission) = super::open_lock_file(&gc.join(super::ADMISSION)) else {
            report.stopped = Some("the admission lock cannot be opened");
            break;
        };
        // Tried for a second (a command registering holds it shared for a
        // moment; one stopped meanwhile must not stop this one for long).
        if !super::poll_lock(&admission, false, None, Duration::from_secs(1)) {
            report.stopped = Some("the admission lock is busy");
            break;
        }
        let live = super::live_commands(cache, super::Listing::Admitted);
        if let Err(reason) = super::protocol_holds(cache, &live) {
            report.stopped = Some(reason);
            break;
        }
        let cutoffs = Cutoffs::of(&live);
        let batch = Instant::now() + BATCH;
        while position < order.len() && Instant::now() < batch {
            let item = &items[order[position]];
            if remove_concurrently(&context, item, &trash, cutoffs, &busy) {
                removed_any(&mut report, item);
            } else {
                kept += unit_size(item).unwrap_or(0);
                kept_linked += item.linked;
            }
            position += 1;
        }
        drop(admission);
        // Commands registering poll the admission lock every 10 ms: a gap of
        // twice that between batches lets each in within one batch (50 ms)
        // instead of the whole removal time, for a third of the throughput
        // at most.
        if position < order.len() {
            std::thread::sleep(BATCH_GAP);
        }
    }
    for item in order[position..].iter().map(|&index| &items[index]) {
        kept += unit_size(item).unwrap_or(0);
        kept_linked += item.linked;
    }
    remaining = remaining.saturating_add(kept + kept_linked);
    linked_removed = linked_removed.saturating_sub(kept_linked);
    // What the cache holds now: the removed entries' blobs still there,
    // each at the share counted for it.
    remaining = remaining.saturating_add(linked_removed);
    report.busy = busy.load(Ordering::Relaxed);
    // The index of what stays (a dry run records the sizes it measured).
    {
        let kept: Vec<IndexRecord> = index
            .into_iter()
            .filter(|record| {
                let kind = match record.code {
                    0 => Kind::Action,
                    1 => Kind::Test,
                    3 => Kind::Tree(TreeKind::Direct),
                    4 => Kind::Tree(TreeKind::Registry),
                    5 => Kind::Tree(TreeKind::Git),
                    6 => Kind::Tree(TreeKind::Builtin),
                    _ => return true,
                };
                !removed_names.contains(&(kind, record.name.clone()))
            })
            .collect();
        Index::write(&gc.join(INDEX), &kept);
    }
    lap(&mut report, "remove");
    // The cache is consistent: the lock goes, then the trash.
    drop(access);
    if !dry_run {
        // Emptying the trash and removing the blobs it unlinked share one
        // bound.
        let trash_deadline = automatic.then(|| Instant::now() + AUTOMATIC_TRASH.max(removal_time));
        let (emptied, orphans) = empty_trash(&trash.root, trash_deadline);
        report.trash_emptied = emptied;
        // Blobs that only the removed entries linked are unlinked now; the
        // scan saw their last use. Exclusive: removed now by it; concurrent:
        // their ctime just moved, so they are recorded and judged once every
        // command live now has ended.
        // Records of blobs still there as recorded.
        let present: HashMap<(u64, u64), i64> = items
            .iter()
            .filter(|item| {
                item.kind == Kind::Blob
                    && recorded.contains_key(&item.inode)
                    && !removed_names.contains(&(Kind::Blob, item.name.clone()))
            })
            .map(|item| (item.inode, item.ctime))
            .collect();
        let mut records: Orphans = recorded
            .into_iter()
            .filter(|(inode, (ctime, _))| present.get(inode) == Some(ctime))
            .collect();
        if shared {
            records.extend(record_unlinked_blobs(
                cache,
                &items,
                &victims,
                &orphans,
                &left_orphans,
            ));
        } else {
            let (freed, left) = collect_unlinked_blobs(
                cache,
                &items,
                &victims,
                &orphans,
                Unlinked {
                    remaining,
                    // The known remainder decides only when exact.
                    budget: report.budget.filter(|_| exact),
                    recent_cutoff,
                    age_cutoff: age_cutoff(Kind::Blob),
                    window_target,
                    deadline: trash_deadline,
                },
            );
            for bytes in freed {
                report.deleted("cas", bytes);
            }
            remaining = left;
            // What the bound left: judged by the next collection by the
            // same last use.
            records.extend(record_unlinked_blobs(
                cache,
                &items,
                &victims,
                &orphans,
                &left_orphans,
            ));
        }
        write_orphans(&orphans_path, &records);
        // Known to be under pressure even while sizing (the known remainder
        // exceeds the budget); known not to be only once sized.
        let pressure_path = gc.join(super::PRESSURE);
        if pressure {
            let _ = fs::write(&pressure_path, b"");
        } else if sized {
            let _ = fs::remove_file(&pressure_path);
        }
        report.remaining = remaining;
        super::write_stamp(
            cache,
            !sized || !emptied || report.stopped.is_some(),
            remaining,
            report.budget,
            // What the stamp says for the next run: an exact run decides;
            // an inexact one decided nothing and keeps what the last said.
            if exact {
                report.over_ceiling
                    && (report.stopped.is_some() || ceiling_cut)
                    && window_target
                        .zip(ceiling)
                        .is_some_and(|(target, ceiling)| target < ceiling)
            } else {
                trimming
            },
        );
        lap(&mut report, "trash after");
    } else {
        report.remaining = remaining;
    }
    report.elapsed = started.elapsed();
    report
}

/// What [`collect_unlinked_blobs`] decides by.
struct Unlinked {
    /// What the cache holds without the removed entries.
    remaining: u64,
    budget: Option<u64>,
    recent_cutoff: i64,
    age_cutoff: Option<i64>,
    /// Above the hard ceiling: the window is no protection down to this.
    window_target: Option<u64>,
    /// Stop then (what is left is judged again by the next collection,
    /// as blobs no entry links).
    deadline: Option<Instant>,
}

/// After the trash was emptied: the blobs that only the removed entries
/// linked (`orphans`: what emptying the trash left with one link), removed
/// by the age limit and the budget like every entry, by the use the scan
/// saw. Returns the bytes of each removed and what the cache holds then.
fn collect_unlinked_blobs(
    cache: &Path,
    items: &[Item],
    victims: &[bool],
    orphans: &HashSet<(u64, u64)>,
    limits: Unlinked,
) -> (Vec<u64>, u64) {
    let cas = cache.join("cas");
    let mut remaining = limits.remaining;
    let mut candidates: Vec<(i64, u64, PathBuf)> = items
        .iter()
        .zip(victims)
        .filter(|(item, victim)| {
            item.kind == Kind::Blob && !**victim && orphans.contains(&item.inode)
        })
        .filter_map(|(item, _)| {
            let path = cas.join(&item.name);
            let metadata = fs::symlink_metadata(&path).ok()?;
            (metadata.is_file() && metadata.nlink() == 1).then(|| {
                // Its share was counted; now all of it is its own.
                remaining = remaining
                    .saturating_sub(item.size.unwrap_or(0))
                    .saturating_add(share(&metadata));
                (item.last_use, share(&metadata), path)
            })
        })
        .collect();
    candidates.sort();
    let mut freed = Vec::new();
    for (last, bytes, path) in candidates {
        if limits
            .deadline
            .is_some_and(|deadline| Instant::now() > deadline)
        {
            break;
        }
        let expired = limits.age_cutoff.is_some_and(|cutoff| last < cutoff);
        let over = (limits.budget.is_some_and(|budget| remaining > budget)
            && last < limits.recent_cutoff)
            || limits
                .window_target
                .is_some_and(|target| remaining > target);
        if (expired || over) && {
            step();
            fs::remove_file(&path).is_ok()
        } {
            remaining = remaining.saturating_sub(bytes);
            freed.push(bytes);
        }
    }
    (freed, remaining)
}

/// After a concurrent collection emptied the trash: the blobs it left
/// unlinked, with the use the scan saw (left in the trash by an earlier
/// collection: unused), for a later collection ([`Orphans`]).
fn record_unlinked_blobs(
    cache: &Path,
    items: &[Item],
    victims: &[bool],
    orphans: &HashSet<(u64, u64)>,
    left: &HashSet<(u64, u64)>,
) -> Orphans {
    let cas = cache.join("cas");
    let mut records = Orphans::new();
    for (item, victim) in items.iter().zip(victims) {
        if item.kind != Kind::Blob
            || *victim
            || !(orphans.contains(&item.inode) || left.contains(&item.inode))
        {
            continue;
        }
        if let Ok(metadata) = fs::symlink_metadata(cas.join(&item.name))
            && metadata.is_file()
            && metadata.nlink() == 1
            && (metadata.dev(), metadata.ino()) == item.inode
        {
            let last = if left.contains(&item.inode) {
                0
            } else {
                item.last_use
            };
            records.insert(item.inode, (ctime_ns(&metadata), last));
        }
    }
    records
}

/// Whether a deleted worktree's state was emptied already (only its lock
/// left): a concurrent collection has nothing more to do there.
fn emptied(sweep: &Sweep) -> bool {
    fs::read_dir(&sweep.path).is_ok_and(|entries| {
        entries
            .flatten()
            .all(|entry| entry.file_name() == crate::output_base::LOCK_NAME)
    })
}

/// Remove `item` while other commands use the cache: only when no live
/// command can be using it by `cutoffs`, checked again under the entry's
/// lock (actions, tests: a hit marks under that lock before it validates)
/// or right before the unlink (blobs: a link or unlink moves the ctime).
fn remove_concurrently(
    context: &Context<'_>,
    item: &Item,
    trash: &Trash,
    cutoffs: Cutoffs,
    busy: &AtomicU64,
) -> bool {
    let cache = context.cache;
    let Some(anchor) = &item.anchor else {
        return false;
    };
    let unchanged = |metadata: &fs::Metadata| {
        metadata.ino() == anchor.ino && mtime_ns(metadata) == anchor.mtime
    };
    let entry = |lock: PathBuf, directory: PathBuf| -> bool {
        // Created when missing: a hit opens (creates) it too.
        let opened = super::open_lock_file(&lock).or_else(|_| {
            fs::create_dir_all(lock.parent().unwrap_or(cache))?;
            super::open_lock_file(&lock)
        });
        let Ok(file) = opened else {
            return false;
        };
        if fs2::FileExt::try_lock_exclusive(&file).is_err() {
            busy.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let _file = Held::new(file);
        let Ok(metadata) = fs::symlink_metadata(context.anchor_path(item.kind, &item.name)) else {
            return false;
        };
        unchanged(&metadata) && last_use(&metadata) < cutoffs.entries && trash.take(&directory)
    };
    match item.kind {
        Kind::Action => entry(
            cache.join("locks").join(format!("{}.lock", item.name)),
            cache.join("actions").join(&item.name),
        ),
        Kind::Test => entry(
            cache
                .join("tests")
                .join("locks")
                .join(format!("{}.lock", item.name)),
            cache.join("tests").join(&item.name),
        ),
        Kind::Blob => {
            let path = cache.join("cas").join(&item.name);
            fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata.nlink() == 1
                    && unchanged(&metadata)
                    && last_use(&metadata).max(metadata.ctime()) < cutoffs.blobs
            }) && {
                step();
                fs::remove_file(&path).is_ok()
            }
        }
        Kind::Download | Kind::Tree(_) => false,
    }
}

/// `<cache>/gc/trash`: what a collection removes is renamed here first.
struct Trash {
    root: PathBuf,
    next: AtomicU64,
}

impl Trash {
    fn new(gc: &Path) -> Self {
        Self {
            root: gc.join(super::TRASH),
            next: AtomicU64::new(0),
        }
    }

    /// Move `path` into the trash (one rename); a directory without write
    /// permission is made writable first (moving a directory updates its
    /// `..`). A path on another file system is removed in place.
    fn take(&self, path: &Path) -> bool {
        let _ = fs::create_dir_all(&self.root);
        let name = format!(
            "{}-{}",
            std::process::id(),
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let destination = self.root.join(name);
        step();
        match fs::rename(path, &destination) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                make_writable(path);
                fs::rename(path, &destination).is_ok()
            }
            Err(_) => remove_in_place(path, None, None),
        }
    }
}

fn make_writable(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.is_dir()
    {
        let mode = metadata.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
        }
    }
}

/// Files (device, inode) whose removal left them one link: a blob that
/// only removed entries linked.
type Inodes = Mutex<HashSet<(u64, u64)>>;

/// Remove `path` (a file, a link or a whole directory, never following
/// links; read-only directories are made writable), stopping at `deadline`.
/// True when it is gone. Regular files of two links note their inode in
/// `orphans` (their other link may be a blob nothing else links now).
fn remove_in_place(path: &Path, deadline: Option<Instant>, orphans: Option<&Inodes>) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return true;
    };
    if !metadata.is_dir() {
        let removed = fs::remove_file(path).is_ok();
        if removed
            && metadata.is_file()
            && metadata.nlink() == 2
            && let Some(orphans) = orphans
        {
            orphans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((metadata.dev(), metadata.ino()));
        }
        return removed
            || fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound);
    }
    make_writable(path);
    let mut complete = true;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if deadline.is_some_and(|deadline| Instant::now() > deadline) {
                return false;
            }
            complete &= remove_in_place(&entry.path(), deadline, orphans);
        }
    }
    complete
        && (fs::remove_dir(path).is_ok()
            || fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound))
}

/// Delete what is in the trash (several processes may: whoever is first).
/// Whether it is empty, and the files it left with one link
/// ([`remove_in_place`]).
fn empty_trash(trash: &Path, deadline: Option<Instant>) -> (bool, HashSet<(u64, u64)>) {
    let entries = list(trash);
    let paths: Vec<PathBuf> = entries.iter().map(|(name, _)| trash.join(name)).collect();
    let complete = std::sync::atomic::AtomicBool::new(true);
    let orphans = Inodes::default();
    super::parallel(&paths, 8, |path| {
        if !remove_in_place(path, deadline, Some(&orphans)) {
            complete.store(false, Ordering::Relaxed);
        }
    });
    let orphans = orphans
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        complete.load(Ordering::Relaxed) && list(trash).is_empty(),
        orphans,
    )
}

fn remove_sweep(context: &Context<'_>, sweep: &Sweep, trash: &Trash, shared: bool) -> bool {
    if let Some(guard) = &sweep.guard {
        return remove_guarded(sweep, guard, trash, shared);
    }
    // Still abandoned (nothing changed it since the scan)?
    let _guard = match &sweep.slot {
        Some(name) if !name.starts_with('#') => {
            match crate::repository_slots::SlotWriter::try_acquire(&context.store, name) {
                Ok(Some(writer)) => Some(writer),
                _ => return false,
            }
        }
        _ => None,
    };
    // A sibling name a spawn bound again since the scan stays.
    if sweep.sibling_name
        && (fs::metadata(&sweep.path).is_ok()
            || !fs::symlink_metadata(&sweep.path).is_ok_and(|metadata| {
                metadata.file_type().is_symlink() && context.stale(&metadata)
            }))
    {
        return false;
    }
    let removed = match fs::symlink_metadata(&sweep.path) {
        Ok(metadata) if metadata.is_dir() => trash.take(&sweep.path),
        Ok(_) => {
            step();
            fs::remove_file(&sweep.path).is_ok()
        }
        Err(_) => false,
    };
    if removed && let Some(also) = &sweep.also {
        let _ = fs::remove_file(also);
    }
    removed
}

/// Remove the state of a deleted worktree or an orphaned `affected`
/// worktree: under its lock (tried without waiting) and while the path that
/// is gone is still gone. A state's lock is inside it: the state is emptied
/// but for its lock, so that a command that opened that lock meanwhile (a
/// checkout re-created at the same path) still shares its inode with the
/// next one; only an exclusive collection removes the lock and the
/// directory, and the record.
fn remove_guarded(sweep: &Sweep, guard: &Guard, trash: &Trash, shared: bool) -> bool {
    let Ok(lock) = super::open_lock_file(&guard.lock) else {
        return false;
    };
    if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        return false;
    }
    let _lock = Held::new(lock);
    if !matches!(fs::symlink_metadata(&guard.gone), Err(error) if error.kind() == ErrorKind::NotFound)
    {
        return false;
    }
    if !guard.inside {
        let removed = trash.take(&sweep.path);
        if removed && let Some(also) = &sweep.also {
            let _ = fs::remove_file(also);
        }
        return removed;
    }
    let mut removed = false;
    let mut complete = true;
    for (name, _) in list(&sweep.path) {
        if name == crate::output_base::LOCK_NAME {
            continue;
        }
        if trash.take(&sweep.path.join(&name)) {
            removed = true;
        } else {
            complete = false;
        }
    }
    if !shared && complete {
        // No bazel-rs process uses the cache: the directory and its lock go
        // too (a process between opening the lock and taking it is the one
        // race left; it then holds a lock nobody else can find).
        step();
        let _ = fs::remove_file(&guard.lock);
        removed |= fs::remove_dir(&sweep.path).is_ok();
        if let Some(also) = &sweep.also {
            let _ = fs::remove_file(also);
        }
    }
    removed
}

fn remove_item(
    context: &Context<'_>,
    item: &Item,
    trash: &Trash,
    pointers: &HashMap<String, Vec<PathBuf>>,
    links: &HashMap<String, Vec<String>>,
    mutable: &HashMap<String, Vec<(String, PathBuf, u64)>>,
    busy: &AtomicU64,
) -> bool {
    let cache = context.cache;
    let store = &context.store;
    // Used since the scan (an earlier binary meanwhile)?
    if item
        .anchor
        .as_ref()
        .is_some_and(|anchor| !anchor.unchanged(&context.anchor_path(item.kind, &item.name)))
    {
        return false;
    }
    let held = |path: PathBuf| -> Result<Option<Held>, ()> {
        try_lock(&path).inspect_err(|()| {
            busy.fetch_add(1, Ordering::Relaxed);
        })
    };
    match item.kind {
        Kind::Action => {
            let Ok(_lock) = held(cache.join("locks").join(format!("{}.lock", item.name))) else {
                return false;
            };
            trash.take(&cache.join("actions").join(&item.name))
        }
        Kind::Test => {
            let Ok(_lock) = held(
                cache
                    .join("tests")
                    .join("locks")
                    .join(format!("{}.lock", item.name)),
            ) else {
                return false;
            };
            trash.take(&cache.join("tests").join(&item.name))
        }
        Kind::Download => {
            step();
            let removed = fs::remove_file(store.join("downloads").join(&item.name)).is_ok();
            let ids = store.join("download_ids").join(&item.name);
            if removed && ids.is_dir() {
                trash.take(&ids);
            }
            removed
        }
        Kind::Blob => {
            // Never one an entry links (now).
            let path = cache.join("cas").join(&item.name);
            fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.nlink() == 1) && {
                step();
                fs::remove_file(&path).is_ok()
            }
        }
        Kind::Tree(kind) => {
            let Ok(_lock) = held(store.join(kind.lock(&item.name))) else {
                return false;
            };
            // The slots that use it, all or none.
            let mut writers = Vec::new();
            let slot_names: Vec<&String> = links
                .get(&item.name)
                .into_iter()
                .flatten()
                .chain(
                    mutable
                        .get(&item.name)
                        .into_iter()
                        .flatten()
                        .map(|(canonical, _, _)| canonical),
                )
                .collect();
            for name in &slot_names {
                if name.starts_with('#') {
                    continue;
                }
                match crate::repository_slots::SlotWriter::try_acquire(store, name) {
                    Ok(Some(writer)) => writers.push(writer),
                    _ => {
                        busy.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                }
            }
            // What makes it trusted first: the pointers naming it (still
            // naming it), its slots, its marker, its manifest; then the
            // tree.
            for pointer in pointers.get(&item.name).into_iter().flatten() {
                if pointer_identity(pointer).as_deref() == Some(item.name.as_str()) {
                    step();
                    let _ = fs::remove_file(pointer);
                }
            }
            let slots = store.join("external");
            for name in links.get(&item.name).into_iter().flatten() {
                let path = slots.join(name);
                if fs::read_link(&path)
                    .is_ok_and(|target| target == crate::repository_slots::link_target(&item.name))
                {
                    step();
                    let _ = fs::remove_file(&path);
                }
            }
            for (canonical, marker, _) in mutable.get(&item.name).into_iter().flatten() {
                if read_marker(marker).is_some_and(|(identity, _)| identity == item.name) {
                    step();
                    let _ = fs::remove_file(marker);
                    trash.take(&crate::repository_slots::slot_path(store, canonical));
                }
            }
            let manifest = store.join(kind.manifest(&item.name));
            step();
            let _ = fs::remove_file(&manifest);
            let removed = trash.take(&store.join(kind.trees()).join(&item.name));
            let _ = fs::remove_file(super::tree_stamp(cache, kind, &item.name));
            drop(writers);
            removed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60;

    thread_local! {
        /// [`super::sizing_limit`] for this test's thread.
        pub(super) static SIZING_LIMIT: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
        /// [`super::sizing_time`] for this test's thread.
        pub(super) static SIZING_TIME: std::cell::Cell<Option<Duration>> =
            const { std::cell::Cell::new(None) };
        /// [`super::available_space`] for this test's thread.
        pub(super) static AVAILABLE: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
        /// [`super::budget_floor`] for this test's thread.
        pub(super) static BUDGET_FLOOR: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
    }

    /// A fake cache whose collections run 100 days in the future, so that
    /// entries can be dated by setting their (future) times: what is not
    /// dated is 100 days old, like every ctime (which cannot be set).
    struct Fixture {
        dir: tempfile::TempDir,
        now: i64,
    }

    /// [`Fixture::holder`]'s process.
    // Only Linux has concurrent collections (they read /proc/locks).
    #[cfg(target_os = "linux")]
    struct Holder(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn set_times(path: &Path, secs: i64) {
        use rustix::fs::{AtFlags, CWD, Timespec, Timestamps};
        let time = Timespec {
            tv_sec: secs,
            tv_nsec: 0,
        };
        rustix::fs::utimensat(
            CWD,
            path,
            &Timestamps {
                last_access: time,
                last_modification: time,
            },
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    fn policy(budget: Budget, max_age: Option<i64>, repo_max_age: Option<i64>) -> Policy {
        let days = |days: i64| Duration::from_secs(u64::try_from(days * DAY).unwrap());
        Policy {
            budget,
            max_age: max_age.map(days),
            repo_max_age: repo_max_age.map(days),
            idle_delay: Duration::ZERO,
            recent: days(1),
        }
    }

    fn id(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                now: now_secs() + 100 * DAY,
            }
        }

        fn cache(&self) -> &Path {
            self.dir.path()
        }

        fn store(&self) -> PathBuf {
            self.cache().join("repositories")
        }

        /// An action entry with one output of `bytes`, last used `ago`
        /// seconds before the fixture's now (None: 100 days).
        fn action(&self, key: &str, bytes: usize, ago: Option<i64>) -> PathBuf {
            let entry = self.cache().join("actions").join(key);
            fs::create_dir_all(entry.join("outputs")).unwrap();
            fs::write(entry.join("outputs/out"), vec![b'x'; bytes]).unwrap();
            fs::write(entry.join("manifest.json"), b"{}").unwrap();
            if let Some(ago) = ago {
                set_times(&entry.join("manifest.json"), self.now - ago);
            }
            entry
        }

        /// A direct tree with its manifest (`refs` named), last used `ago`.
        fn direct_tree(&self, n: u8, refs: &[String], ago: Option<i64>) -> PathBuf {
            let store = self.store();
            let tree = store.join("direct/trees").join(id(n));
            fs::create_dir_all(tree.join("sub")).unwrap();
            fs::write(tree.join("sub/file"), b"content").unwrap();
            fs::create_dir_all(store.join("direct/manifests")).unwrap();
            let manifest = store
                .join("direct/manifests")
                .join(format!("{}.json", id(n)));
            let refs: Vec<String> = refs.iter().map(|r| format!("\"{r}\"")).collect();
            fs::write(
                &manifest,
                format!("{{\"format\":1,\"refs\":[{}]}}", refs.join(",")),
            )
            .unwrap();
            if let Some(ago) = ago {
                set_times(&manifest, self.now - ago);
            }
            tree
        }

        fn pointer(&self, spec: &str, n: u8) -> PathBuf {
            let specs = self.store().join("direct/specs");
            fs::create_dir_all(&specs).unwrap();
            let path = specs.join(spec);
            fs::write(
                &path,
                format!("{{\"format\":1,\"identity\":\"{}\"}}\n", id(n)),
            )
            .unwrap();
            path
        }

        fn registry_tree(&self, n: u8, ago: Option<i64>) -> PathBuf {
            let trees = self.store().join("trees");
            fs::create_dir_all(trees.join(id(n))).unwrap();
            fs::write(trees.join(id(n)).join("MODULE.bazel"), b"module()").unwrap();
            let manifest = trees.join(format!("{}.json", id(n)));
            fs::write(&manifest, b"{}").unwrap();
            if let Some(ago) = ago {
                set_times(&manifest, self.now - ago);
            }
            trees.join(id(n))
        }

        fn collect(&self, policy: &Policy) -> Report {
            self.run(policy, Mode::Explicit { dry_run: false })
        }

        /// Another process using the cache (a command): it holds the cache
        /// lock shared and, with `registration` (start, resolution), is a
        /// live command under its own pid; killed when dropped.
        #[cfg(target_os = "linux")]
        fn holder(&self, registration: Option<(i64, i64)>) -> Holder {
            use std::io::BufRead as _;
            let mut command = std::process::Command::new("python3");
            command
                .args([
                    "-c",
                    "import fcntl, os, sys, time\n\
                     cache = sys.argv[1]\n\
                     if len(sys.argv) > 2:\n\
                     \x20   live = os.path.join(cache, 'gc', 'live')\n\
                     \x20   os.makedirs(live, exist_ok=True)\n\
                     \x20   fd = os.open(os.path.join(live, '%d-holder' % os.getpid()), os.O_CREAT | os.O_WRONLY, 0o644)\n\
                     \x20   fcntl.flock(fd, fcntl.LOCK_EX)\n\
                     \x20   os.write(fd, ('bazel-rs live 1\\n%s\\n%s\\n' % (sys.argv[2], sys.argv[3])).encode())\n\
                     lock = os.open(cache, os.O_RDONLY)\n\
                     fcntl.flock(lock, fcntl.LOCK_SH)\n\
                     print('ready', flush=True)\n\
                     time.sleep(60)\n",
                ])
                .arg(self.cache())
                .stdout(std::process::Stdio::piped());
            if let Some((start, resolution)) = registration {
                command.arg(start.to_string()).arg(resolution.to_string());
            }
            let mut child = command.spawn().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.as_mut().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "ready\n");
            Holder(child)
        }

        /// An automatic collection while others use the cache.
        fn shared(&self, policy: &Policy) -> Report {
            let directory = super::super::directory(self.cache());
            fs::create_dir_all(&directory).unwrap();
            let lock = File::open(self.cache()).unwrap();
            fs2::FileExt::lock_shared(&lock).unwrap();
            let collector = File::create(directory.join("collector")).unwrap();
            fs2::FileExt::lock_exclusive(&collector).unwrap();
            collect_at(
                self.cache(),
                policy,
                Mode::Automatic,
                Access::Shared { lock, collector },
                None,
                self.now,
            )
        }

        fn run(&self, policy: &Policy, mode: Mode) -> Report {
            let directory = super::super::directory(self.cache());
            fs::create_dir_all(&directory).unwrap();
            let lock = File::create(directory.join("lock")).unwrap();
            collect_at(
                self.cache(),
                policy,
                mode,
                Access::Exclusive(Some(lock)),
                None,
                self.now,
            )
        }
    }

    #[test]
    fn the_size_budget_keeps_the_most_recently_used_entries() {
        let fixture = Fixture::new();
        let entries: Vec<PathBuf> = (0..5)
            .map(|n| fixture.action(&id(n), 64 << 10, Some((10 - 2 * i64::from(n)) * DAY)))
            .collect();
        // Used within the recent window: never removed by the budget.
        let fresh = fixture.action(&id(9), 64 << 10, Some(3600));
        let dry = fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        assert_eq!(dry.deleted_entries, 0);
        let per_entry = dry.total_bytes / 6;
        let report = fixture.collect(&policy(
            Budget::Bytes(per_entry * 4 + per_entry / 2),
            None,
            None,
        ));
        assert_eq!(report.deleted_entries, 2, "{report:?}");
        assert!(!entries[0].exists() && !entries[1].exists());
        assert!(entries[2..].iter().all(|entry| entry.exists()));
        assert!(fresh.exists());
        // A budget below what was used recently leaves that while it fits
        // the hard ceiling (twice the budget).
        let report = fixture.collect(&policy(Budget::Bytes(per_entry * 3 / 4), None, None));
        assert!(entries.iter().all(|entry| !entry.exists()));
        assert!(fresh.exists() && !report.over_ceiling, "{report:?}");
        assert!(fixture.cache().join("gc/pressure").exists());
        // Above the ceiling the window is no protection.
        let report = fixture.collect(&policy(Budget::Bytes(per_entry / 4), None, None));
        assert!(!fresh.exists() && report.over_ceiling, "{report:?}");
        assert!(list(&fixture.cache().join("gc/trash")).is_empty());
    }

    #[test]
    fn above_the_hard_ceiling_the_least_recently_used_go_down_to_the_budget() {
        let fixture = Fixture::new();
        // All used within the recent window, the oldest first.
        let entries: Vec<PathBuf> = (0..6)
            .map(|n| fixture.action(&id(n), 64 << 10, Some(3600 - 500 * i64::from(n))))
            .collect();
        let dry = fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        let per_entry = dry.total_bytes / 6;
        // Six entries above a ceiling of five: down to two and a half.
        let report = fixture.collect(&policy(Budget::Bytes(per_entry * 5 / 2), None, None));
        assert!(report.over_ceiling, "{report:?}");
        assert_eq!(report.ceiling, Some(per_entry * 5 / 2 * 2));
        assert_eq!(report.deleted_entries, 4, "{report:?}");
        assert!(entries[..4].iter().all(|entry| !entry.exists()));
        assert!(entries[4..].iter().all(|entry| entry.exists()));
        assert!(report.remaining <= per_entry * 5 / 2, "{report:?}");
        assert!(fixture.cache().join("gc/pressure").exists());
        let line = report.automatic_line().unwrap();
        assert!(line.contains("over the hard ceiling of"), "{line}");
        // Sizing unfinished, already over the budget, nothing removed yet:
        // said so.
        let sizing = Report {
            total_bytes: 3 << 30,
            sizing_over: Some(1 << 30),
            sizing: Some((12, 40)),
            ..Report::default()
        };
        let line = sizing.automatic_line().unwrap();
        assert_eq!(
            line,
            "sizing the cache: 3.0 GiB measured so far (12 of 40 entries sized), \
             over the budget of 1.0 GiB (the next command continues)"
        );
        // Within the budget again: no pressure, nothing to say.
        let report = fixture.collect(&policy(Budget::Bytes(per_entry * 4), None, None));
        assert_eq!(report.deleted_entries, 0);
        assert!(!fixture.cache().join("gc/pressure").exists());
        assert_eq!(report.automatic_line(), None);
        let stamp = fs::read_to_string(fixture.cache().join("gc/stamp")).unwrap();
        assert!(
            stamp.contains(&format!("budget {}\n", per_entry * 4)),
            "{stamp}"
        );
    }

    #[test]
    fn the_budget_counts_the_cas_links_an_entry_frees() {
        let fixture = Fixture::new();
        let cas = fixture.cache().join("cas");
        fs::create_dir_all(&cas).unwrap();
        // Six entries in the window, each output linked into the CAS.
        let entries: Vec<PathBuf> = (0..6)
            .map(|n| {
                let entry = fixture.action(&id(n), 256 << 10, Some(3600 - 500 * i64::from(n)));
                fs::hard_link(
                    entry.join("outputs/out"),
                    cas.join(format!("{}-555", id(n))),
                )
                .unwrap();
                entry
            })
            .collect();
        let dry = fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        // Above the ceiling (0.8 of the cache): removing the four least
        // recently used (with their blobs) reaches 0.4 of it, three would
        // not.
        let report = fixture.collect(&policy(Budget::Bytes(dry.total_bytes * 2 / 5), None, None));
        assert!(report.over_ceiling, "{report:?}");
        assert!(
            entries[..4].iter().all(|entry| !entry.exists()),
            "{report:?}"
        );
        assert!(
            entries[4..].iter().all(|entry| entry.exists()),
            "{report:?}"
        );
        assert_eq!(report.categories["cas"].deleted, 4, "{report:?}");
        assert!(report.remaining <= dry.total_bytes * 2 / 5, "{report:?}");
    }

    /// Six action entries of the same size, used `ago(n)` seconds before
    /// the fixture's now; their unit size; no index (nothing sized).
    fn unsized_entries(fixture: &Fixture, ago: impl Fn(u8) -> i64) -> (Vec<PathBuf>, u64) {
        let entries: Vec<PathBuf> = (0..6)
            .map(|n| fixture.action(&id(n), 64 << 10, Some(ago(n))))
            .collect();
        let dry = fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        fs::remove_file(fixture.cache().join("gc").join(INDEX)).unwrap();
        (entries, dry.total_bytes / 6)
    }

    /// An automatic collection sizing at most `limit` new entries.
    fn sizing_at_most(
        fixture: &Fixture,
        limit: usize,
        policy: &Policy,
        own: Option<&Own>,
    ) -> Report {
        SIZING_LIMIT.with(|cell| cell.set(Some(limit)));
        let directory = super::super::directory(fixture.cache());
        fs::create_dir_all(&directory).unwrap();
        let lock = File::create(directory.join("lock")).unwrap();
        let report = collect_at(
            fixture.cache(),
            policy,
            Mode::Automatic,
            Access::Exclusive(Some(lock)),
            own,
            fixture.now,
        );
        SIZING_LIMIT.with(|cell| cell.set(None));
        report
    }

    #[test]
    fn unfinished_sizing_over_the_ceiling_removes_the_known_least_recently_used() {
        let fixture = Fixture::new();
        // All in the window, the oldest first.
        let (entries, per_entry) = unsized_entries(&fixture, |n| 3600 - 300 * i64::from(n));
        // Three sized (the least recently used), known 3 × the entry: over a
        // ceiling of 2 ×; down to the budget (1 ×) over known sizes: two go,
        // never an unsized one, never more than the known excess.
        let report = sizing_at_most(
            &fixture,
            3,
            &policy(Budget::Bytes(per_entry), None, None),
            None,
        );
        assert_eq!(report.sizing, Some((3, 6)), "{report:?}");
        assert!(report.over_ceiling, "{report:?}");
        assert_eq!(report.deleted_entries, 2, "{report:?}");
        assert!(!entries[0].exists() && !entries[1].exists());
        assert!(entries[2..].iter().all(|entry| entry.exists()));
        let line = report.automatic_line().unwrap();
        assert!(
            line.contains(" (sizing: 3 of 6 entries sized so far; budget "),
            "{line}"
        );
        assert!(line.contains(", over the hard ceiling of "), "{line}");
        // The sizes stay in the index: the next run sizes the next three.
        let report = sizing_at_most(
            &fixture,
            3,
            &policy(Budget::Bytes(per_entry), None, None),
            None,
        );
        assert_eq!(report.sizing, None, "{report:?}");
        assert!(report.sized);
    }

    /// An action entry `n` whose output is hardlinked into the CAS (as
    /// every published output is), last used `ago` seconds before now.
    fn linked_action(fixture: &Fixture, n: u8, ago: i64) -> PathBuf {
        let entry = fixture.action(&id(n), 64 << 10, Some(ago));
        let cas = fixture.cache().join("cas");
        fs::create_dir_all(&cas).unwrap();
        fs::hard_link(
            entry.join("outputs/out"),
            cas.join(format!("{}-555", id(n))),
        )
        .unwrap();
        entry
    }

    #[test]
    fn a_walk_stops_at_the_first_unsized_entry() {
        // The counterexample of the review: everything outside the window;
        // e1 and e2 the oldest and unsized, e3 and e4 sized; each entry's
        // output shares its inode with a blob (sized: its stat). With the
        // budget at half the cache the complete collection removes e1 and
        // e2 and keeps e3 and e4.
        let fixture = Fixture::new();
        let e3 = linked_action(&fixture, 3, 3 * DAY);
        let e4 = linked_action(&fixture, 4, 2 * DAY);
        let pair = fixture
            .run(
                &policy(Budget::Off, None, None),
                Mode::Explicit { dry_run: true },
            )
            .total_bytes
            / 2;
        let e1 = linked_action(&fixture, 1, 5 * DAY);
        let e2 = linked_action(&fixture, 2, 4 * DAY);
        let complete = 4 * pair;
        // Partial: the walk meets e1 first and stops — never e3.
        let report = sizing_at_most(
            &fixture,
            0,
            &policy(Budget::Bytes(complete / 2), None, None),
            None,
        );
        assert!(report.cut && report.deleted_entries == 0, "{report:?}");
        assert!(e1.exists() && e2.exists() && e3.exists() && e4.exists());
        // Far above the known ceiling, too: no ceiling after a cut walk.
        let report = sizing_at_most(
            &fixture,
            0,
            &policy(Budget::Bytes(pair / 2), None, None),
            None,
        );
        assert!(report.cut && !report.over_ceiling, "{report:?}");
        assert_eq!(report.deleted_entries, 0, "{report:?}");
        assert!(e3.exists() && e4.exists());
        // Sized (an explicit collection): the complete decision.
        let report = fixture.collect(&policy(Budget::Bytes(complete / 2), None, None));
        assert!(!report.cut, "{report:?}");
        assert!(
            !e1.exists() && !e2.exists() && e3.exists() && e4.exists(),
            "{report:?}"
        );
    }

    #[test]
    fn an_unsized_entry_taken_by_age_leaves_the_budget_undecided() {
        // The re-check's counterexample: `a` unsized and past the age limit,
        // its output's CAS half (large) among the known sizes; e1 sized,
        // outside the window. With the budget at e1 and its blob, the
        // complete collection takes `a` by age and keeps e1 (what remains
        // is the budget).
        let fixture = Fixture::new();
        let e1 = linked_action(&fixture, 1, 2 * DAY);
        let pair = fixture
            .run(
                &policy(Budget::Off, None, None),
                Mode::Explicit { dry_run: true },
            )
            .total_bytes;
        let a = fixture.action(&id(2), 640 << 10, Some(100 * DAY));
        let cas = fixture.cache().join("cas");
        fs::hard_link(a.join("outputs/out"), cas.join(format!("{}-555", id(2)))).unwrap();
        let report = sizing_at_most(
            &fixture,
            0,
            &policy(Budget::Bytes(pair), Some(60), None),
            None,
        );
        assert!(report.cut, "{report:?}");
        assert!(!a.exists(), "{report:?}");
        assert!(e1.exists(), "{report:?}");
        // (Its blob, unlinked then, goes by age too.)
        assert_eq!(report.categories["actions"].deleted, 1, "{report:?}");
        // Sized: the same decision.
        let e3 = linked_action(&fixture, 3, 100 * DAY);
        let report = fixture.collect(&policy(Budget::Bytes(pair), Some(60), None));
        assert!(!report.cut && !e3.exists() && e1.exists(), "{report:?}");
    }

    #[test]
    fn a_hot_entry_sized_long_ago_survives_an_unfinished_ceiling() {
        // The upgrade on the CI host: an index sized in listing order, an
        // entry in it hit a minute ago (the newest), older ones unsized.
        let fixture = Fixture::new();
        let hot = linked_action(&fixture, 9, 3600);
        fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        set_times(
            &fixture
                .cache()
                .join("actions")
                .join(id(9))
                .join("manifest.json"),
            fixture.now - 60,
        );
        let older: Vec<PathBuf> = (0..5)
            .map(|n| linked_action(&fixture, n, 3000 - 100 * i64::from(n)))
            .collect();
        // Far above the ceiling by known sizes (the blobs and the hot
        // entry): the ceiling applies, and its walk stops at the oldest
        // (unsized) entry.
        let report = sizing_at_most(&fixture, 0, &policy(Budget::Bytes(1), None, None), None);
        assert!(report.over_ceiling, "{report:?}");
        assert_eq!(report.deleted_entries, 0, "{report:?}");
        assert!(hot.exists() && older.iter().all(|entry| entry.exists()));
        // It goes on from there next time (the stamp).
        let stamp = fs::read_to_string(fixture.cache().join("gc/stamp")).unwrap();
        assert!(stamp.contains("trimming"), "{stamp}");
        // Sizing the two oldest: they go, the hot one stays.
        let report = sizing_at_most(&fixture, 2, &policy(Budget::Bytes(1), None, None), None);
        assert!(!older[0].exists() && !older[1].exists(), "{report:?}");
        assert!(hot.exists() && older[2..].iter().all(|entry| entry.exists()));
    }

    #[test]
    fn an_entry_started_is_sized_whole() {
        let fixture = Fixture::new();
        let entry = fixture.action(&id(1), 10, Some(2 * DAY));
        // Its walk takes far longer than the sizing time.
        for n in 0..4000 {
            fs::write(entry.join(format!("outputs/f{n}")), b"x").unwrap();
        }
        SIZING_TIME.with(|cell| cell.set(Some(Duration::from_millis(1))));
        let directory = super::super::directory(fixture.cache());
        fs::create_dir_all(&directory).unwrap();
        let lock = File::create(directory.join("lock")).unwrap();
        let report = collect_at(
            fixture.cache(),
            &policy(Budget::Off, None, None),
            Mode::Automatic,
            Access::Exclusive(Some(lock)),
            None,
            fixture.now,
        );
        SIZING_TIME.with(|cell| cell.set(None));
        assert!(report.sized, "{report:?}");
        assert!(report.total_bytes > 4000 * 512, "{report:?}");
    }

    #[test]
    fn unfinished_sizing_keeps_the_protections() {
        let fixture = Fixture::new();
        let (entries, per_entry) = unsized_entries(&fixture, |n| 3600 - 300 * i64::from(n));
        // The collecting command used the least recently used one: kept.
        let own = Own {
            start: fixture.now,
            keys: [key_prefix(&id(0)).unwrap()].into_iter().collect(),
        };
        let report = sizing_at_most(
            &fixture,
            4,
            &policy(Budget::Bytes(per_entry), None, None),
            Some(&own),
        );
        assert!(report.over_ceiling, "{report:?}");
        assert!(entries[0].exists(), "{report:?}");
        assert!(!entries[1].exists() && !entries[2].exists() && !entries[3].exists());
        assert!(entries[4].exists() && entries[5].exists());
    }

    #[test]
    fn unfinished_sizing_over_the_budget_runs_the_soft_pass_on_known_sizes() {
        let fixture = Fixture::new();
        // Three outside the window (2 to 4 days), three inside.
        let (entries, per_entry) = unsized_entries(&fixture, |n| {
            if n < 3 {
                (4 - i64::from(n)) * DAY
            } else {
                3600
            }
        });
        // Four sized: three outside the window, one inside (known 4 ×), a
        // budget of 2 × (ceiling 4 ×: not above it). The soft pass takes the
        // two least recently used outside the window, down to 2 × known.
        let report = sizing_at_most(
            &fixture,
            4,
            &policy(Budget::Bytes(per_entry * 2), None, None),
            None,
        );
        assert!(!report.over_ceiling, "{report:?}");
        assert_eq!(report.deleted_entries, 2, "{report:?}");
        assert!(!entries[0].exists() && !entries[1].exists());
        assert!(entries[2..].iter().all(|entry| entry.exists()));
        // Not known to be over the budget after it: no pressure (and none
        // cleared while sizing is unfinished).
        assert!(!fixture.cache().join("gc/pressure").exists());
    }

    /// An automatic collection (sizing at most `limit` new entries, None:
    /// all) as if the file system had `available` bytes free, with an
    /// automatic budget floor of one byte.
    fn automatic_with(fixture: &Fixture, available: u64, limit: Option<usize>) -> Report {
        AVAILABLE.with(|cell| cell.set(Some(available)));
        BUDGET_FLOOR.with(|cell| cell.set(Some(1)));
        SIZING_LIMIT.with(|cell| cell.set(limit));
        let directory = super::super::directory(fixture.cache());
        fs::create_dir_all(&directory).unwrap();
        let lock = File::create(directory.join("lock")).unwrap();
        let report = collect_at(
            fixture.cache(),
            &policy(Budget::Auto, None, None),
            Mode::Automatic,
            Access::Exclusive(Some(lock)),
            None,
            fixture.now,
        );
        AVAILABLE.with(|cell| cell.set(None));
        BUDGET_FLOOR.with(|cell| cell.set(None));
        SIZING_LIMIT.with(|cell| cell.set(None));
        report
    }

    #[test]
    fn the_automatic_ceiling_is_half_of_what_the_cache_could_have() {
        let fixture = Fixture::new();
        // Six entries used within the window, the oldest first.
        let entries: Vec<PathBuf> = (0..6)
            .map(|n| fixture.action(&id(n), 64 << 10, Some(3600 - 500 * i64::from(n))))
            .collect();
        let total = fixture
            .run(
                &policy(Budget::Off, None, None),
                Mode::Explicit { dry_run: true },
            )
            .total_bytes;
        let per_entry = total / 6;
        // As much free as the cache: budget 10 % of twice the cache, the
        // ceiling half of it — the cache itself. Above twice the budget,
        // not above the ceiling: nothing recent goes.
        let report = automatic_with(&fixture, total, None);
        let (budget, ceiling) = super::super::automatic_limits(total, total, 1);
        assert_eq!(
            (report.budget, report.ceiling),
            (Some(budget), Some(ceiling))
        );
        assert_eq!(ceiling, total);
        assert!(total > 2 * budget);
        assert!(
            !report.over_ceiling && report.deleted_entries == 0,
            "{report:?}"
        );
        assert!(entries.iter().all(|entry| entry.exists()));
        // Above half the ceiling: pressure (an in-window trim is within
        // reach).
        assert!(fixture.cache().join("gc/pressure").exists());
        let line = report.automatic_line();
        assert_eq!(line, None);
        // A third as much free: the ceiling (two thirds of the cache) is
        // exceeded; the trim goes down to the ceiling, not the budget.
        let report = automatic_with(&fixture, total / 3, None);
        let (budget, ceiling) = super::super::automatic_limits(total / 3, total, 1);
        assert_eq!(report.ceiling, Some(ceiling));
        assert!(report.over_ceiling, "{report:?}");
        assert!(ceiling > budget * 2, "{report:?}");
        assert!(
            report.remaining <= ceiling && report.remaining + per_entry > ceiling,
            "{report:?}"
        );
        assert_eq!(report.deleted_entries, 2, "{report:?}");
        assert!(!entries[0].exists() && !entries[1].exists());
        assert!(entries[2..].iter().all(|entry| entry.exists()));
        let line = report.automatic_line().unwrap();
        assert!(
            line.contains(&format!(
                "over the hard ceiling of {})",
                super::super::display_bytes(ceiling)
            )),
            "{line}"
        );
    }

    #[test]
    fn no_automatic_ceiling_while_sizing() {
        let fixture = Fixture::new();
        let entries: Vec<PathBuf> = (0..6)
            .map(|n| fixture.action(&id(n), 64 << 10, Some(3600 - 500 * i64::from(n))))
            .collect();
        // Nothing sized, no space free: still no in-window trim (the
        // ceiling needs the complete size).
        let report = automatic_with(&fixture, 0, Some(0));
        assert!(!report.sized && report.ceiling.is_none(), "{report:?}");
        assert!(
            report.ceiling_once_sized && !report.over_ceiling,
            "{report:?}"
        );
        assert_eq!(report.deleted_entries, 0, "{report:?}");
        assert!(entries.iter().all(|entry| entry.exists()));
        // Sized: the ceiling (half the cache with nothing free) applies.
        let report = automatic_with(&fixture, 0, None);
        assert!(report.sized && report.over_ceiling, "{report:?}");
        assert_eq!(report.deleted_entries, 3, "{report:?}");
        assert!(entries[3..].iter().all(|entry| entry.exists()));
    }

    #[test]
    fn a_trim_cut_short_goes_on_down_to_the_budget() {
        let fixture = Fixture::new();
        let entries: Vec<PathBuf> = (0..4)
            .map(|n| fixture.action(&id(n), 64 << 10, Some(3600 - 500 * i64::from(n))))
            .collect();
        let dry = fixture.run(
            &policy(Budget::Off, None, None),
            Mode::Explicit { dry_run: true },
        );
        let budget = Budget::Bytes(dry.total_bytes / 4 * 5 / 2);
        // Below the ceiling: the window keeps all.
        let report = fixture.collect(&policy(budget, None, None));
        assert_eq!(report.deleted_entries, 0, "{report:?}");
        // The last collection was trimming when its time ran out.
        super::super::write_stamp(fixture.cache(), true, dry.total_bytes, None, true);
        let report = fixture.collect(&policy(budget, None, None));
        assert!(report.over_ceiling && report.trim_continued, "{report:?}");
        assert_eq!(report.deleted_entries, 2, "{report:?}");
        assert!(!entries[0].exists() && !entries[1].exists() && entries[3].exists());
        let line = report.automatic_line().unwrap();
        assert!(
            line.contains("trimming on from above the hard ceiling"),
            "{line}"
        );
        let stamp = fs::read_to_string(fixture.cache().join("gc/stamp")).unwrap();
        assert!(!stamp.contains("trimming"), "{stamp}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_concurrent_collection_keeps_what_live_commands_may_use() {
        let fixture = Fixture::new();
        let now = fixture.now;
        let old = fixture.action(&id(1), 1000, Some(10 * DAY));
        // Used before the live command started (an hour ago, resolution
        // 0): only the ceiling takes it.
        let before = fixture.action(&id(2), 1000, Some(3 * 3600));
        // Used since: kept.
        let in_use = fixture.action(&id(3), 1000, Some(1800));
        // Old, but a hit holds its lock: kept.
        let checking = fixture.action(&id(4), 1000, Some(10 * DAY));
        let locks = fixture.cache().join("locks");
        fs::create_dir_all(&locks).unwrap();
        let hit = File::create(locks.join(format!("{}.lock", id(4)))).unwrap();
        fs2::FileExt::lock_shared(&hit).unwrap();
        // Trees wait for an exclusive collection.
        let tree = fixture.direct_tree(5, &[], Some(30 * DAY));
        fixture.pointer("spec", 5);
        // An unlinked blob (its ctime is the fixture's 100 days ago) goes; a
        // linked one stays.
        let cas = fixture.cache().join("cas");
        fs::create_dir_all(&cas).unwrap();
        let unlinked = cas.join(format!("{}-444", id(6)));
        fs::write(&unlinked, b"copy").unwrap();
        let linked = cas.join(format!("{}-555", id(3)));
        fs::hard_link(in_use.join("outputs/out"), &linked).unwrap();
        let live = fixture.holder(Some((now - 3600, 0)));
        let report = fixture.shared(&policy(Budget::Bytes(1), Some(5), Some(14)));
        assert_eq!(report.concurrent, Some(1));
        assert!(
            report.over_ceiling && report.stopped.is_none(),
            "{report:?}"
        );
        assert!(!old.exists() && !before.exists(), "{report:?}");
        assert!(in_use.exists() && checking.exists() && tree.exists());
        assert!(!unlinked.exists() && linked.exists());
        assert_eq!(report.busy, 1);
        let line = report.automatic_line().unwrap();
        assert!(
            line.contains("while 1 other command used the cache"),
            "{line}"
        );
        // The command ended (its registration is stale now) and the hit is
        // done: they go too, while a command started now runs.
        drop(live);
        // (Unlocked explicitly, crate::file_lock.)
        crate::file_lock::release(hit);
        let _now = fixture.holder(Some((now, 0)));
        let report = fixture.shared(&policy(Budget::Bytes(1), Some(5), Some(14)));
        assert_eq!(report.concurrent, Some(1));
        assert!(!in_use.exists() && !checking.exists() && tree.exists());
        assert_eq!(list(&fixture.cache().join("gc/live")).len(), 1);
        // The blob the removed entry linked was recorded, and goes once no
        // command that was live then runs.
        assert!(fs::symlink_metadata(&linked).is_ok());
        assert!(fixture.cache().join("gc/orphans").exists());
        let report = fixture.shared(&policy(Budget::Bytes(1), Some(5), Some(14)));
        assert!(fs::symlink_metadata(&linked).is_err(), "{report:?}");
    }

    #[test]
    fn the_collecting_command_keeps_what_it_used_above_the_ceiling() {
        let fixture = Fixture::new();
        let hit = fixture.action(&id(1), 1000, Some(3 * 3600));
        let published = fixture.action(&id(2), 1000, Some(60));
        let other = fixture.action(&id(3), 1000, Some(2 * 3600));
        let directory = super::super::directory(fixture.cache());
        fs::create_dir_all(&directory).unwrap();
        let lock = File::create(directory.join("lock")).unwrap();
        let own = Own {
            start: fixture.now - 600,
            keys: [key_prefix(&id(1)).unwrap()].into_iter().collect(),
        };
        let report = collect_at(
            fixture.cache(),
            &policy(Budget::Bytes(1), None, None),
            Mode::Automatic,
            Access::Exclusive(Some(lock)),
            Some(&own),
            fixture.now,
        );
        assert!(report.over_ceiling, "{report:?}");
        assert!(hit.exists() && published.exists() && !other.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_concurrent_collection_stops_for_a_lock_holder_outside_the_protocol() {
        let fixture = Fixture::new();
        let old = fixture.action(&id(1), 1000, Some(10 * DAY));
        // An earlier binary: another process holding the cache lock,
        // registered nowhere (one process, killed below).
        let mut earlier = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl, os, sys, time\n\
                 fd = os.open(sys.argv[1], os.O_RDONLY)\n\
                 fcntl.flock(fd, fcntl.LOCK_SH)\n\
                 time.sleep(60)\n",
            ])
            .arg(fixture.cache())
            .spawn()
            .unwrap();
        let ino = fs::metadata(fixture.cache()).unwrap().ino();
        let waited = Instant::now();
        while !fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| line.contains(&format!(":{ino} ")))
        {
            assert!(
                waited.elapsed() < Duration::from_secs(10),
                "flock never locked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let report = fixture.shared(&policy(Budget::Off, Some(5), None));
        let _ = earlier.kill();
        let _ = earlier.wait();
        assert!(report.stopped.is_some() && old.exists(), "{report:?}");
        assert!(report.automatic_line().unwrap().contains("stopped: "));
        // Nobody else visible: hidden users (another namespace or host).
        let report = fixture.shared(&policy(Budget::Off, Some(5), None));
        assert!(
            report
                .stopped
                .is_some_and(|reason| reason.contains("not visible")),
            "{report:?}"
        );
        assert!(old.exists());
        // A command of this version: removed.
        let _registered = fixture.holder(Some((fixture.now, 0)));
        fixture.shared(&policy(Budget::Off, Some(5), None));
        assert!(!old.exists());
    }

    #[test]
    fn orphaned_affected_worktrees_and_dead_states_go_under_their_locks() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let directory = cache.join("affected-worktrees/0123456789abcdef");
        let orphan = directory.join("checkout");
        fs::create_dir_all(orphan.join("src")).unwrap();
        let gone = fixture.dir.path().join("gone-repo");
        fs::write(
            orphan.join(".git"),
            format!("gitdir: {}/.git/worktrees/checkout\n", gone.display()),
        )
        .unwrap();
        let repository = fixture.dir.path().join("repo");
        fs::create_dir_all(repository.join(".git/worktrees/checkout-head")).unwrap();
        let alive = directory.join("checkout-head");
        fs::create_dir_all(&alive).unwrap();
        fs::write(
            alive.join(".git"),
            format!(
                "gitdir: {}/.git/worktrees/checkout-head\n",
                repository.display()
            ),
        )
        .unwrap();
        // A run of `affected` holds the lock: kept.
        let run = File::create(directory.join("checkout.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&run).unwrap();
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(orphan.exists() && alive.exists());
        // Unlocked explicitly: closed alone, the lock stays held while a
        // child another test forks meanwhile keeps a copy (until its exec;
        // crate::file_lock).
        crate::file_lock::release(run);
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(!orphan.exists() && alive.exists());
        assert!(directory.join("checkout.lock").exists());
        // The state of a deleted worktree: kept while a command holds its
        // output base lock; emptied but for that lock by a concurrent
        // collection; removed with its record by an exclusive one.
        let state = cache.join("worktrees/gone-1");
        fs::create_dir_all(state.join("snapshots")).unwrap();
        fs::write(state.join("snapshots/s"), b"snapshot").unwrap();
        let records = cache.join("gc/worktrees");
        fs::create_dir_all(&records).unwrap();
        fs::write(records.join("gone-1"), format!("{}\n", gone.display())).unwrap();
        let command = File::create(state.join("lock")).unwrap();
        fs2::FileExt::lock_shared(&command).unwrap();
        fixture.shared(&policy(Budget::Off, None, None));
        assert!(state.join("snapshots/s").exists());
        crate::file_lock::release(command);
        fixture.shared(&policy(Budget::Off, None, None));
        assert!(!state.join("snapshots").exists() && state.join("lock").exists());
        assert!(records.join("gone-1").exists());
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(!state.exists() && !records.join("gone-1").exists());
    }

    #[test]
    fn age_limits_remove_unused_entries_and_whole_trees() {
        let fixture = Fixture::new();
        let old = fixture.action(&id(1), 10, Some(61 * DAY));
        let kept = fixture.action(&id(2), 10, Some(59 * DAY));
        let old_tree = fixture.direct_tree(3, &[], Some(15 * DAY));
        let old_pointer = fixture.pointer("spec-a", 3);
        let kept_tree = fixture.direct_tree(4, &[], Some(13 * DAY));
        let kept_pointer = fixture.pointer("spec-b", 4);
        // An ordinary slot linking the old tree goes with it.
        let slots = fixture.store().join("external");
        fs::create_dir_all(&slots).unwrap();
        fs::create_dir_all(fixture.store().join("direct/locks")).unwrap();
        std::os::unix::fs::symlink(
            crate::repository_slots::link_target(&id(3)),
            slots.join("old_repo"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            crate::repository_slots::link_target(&id(4)),
            slots.join("kept_repo"),
        )
        .unwrap();
        // A stamp newer than the manifest is the tree's last use.
        let stamped = fixture.direct_tree(5, &[], Some(30 * DAY));
        fixture.pointer("spec-c", 5);
        let stamp = super::super::tree_stamp(fixture.cache(), TreeKind::Direct, &id(5));
        fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        fs::write(&stamp, b"").unwrap();
        set_times(&stamp, fixture.now - DAY);
        let report = fixture.collect(&policy(Budget::Off, Some(60), Some(14)));
        assert!(!old.exists() && kept.exists());
        assert!(!old_tree.exists() && !old_pointer.exists());
        assert!(
            !fixture
                .store()
                .join(format!("direct/manifests/{}.json", id(3)))
                .exists()
        );
        assert!(fs::symlink_metadata(slots.join("old_repo")).is_err());
        assert!(kept_tree.exists() && kept_pointer.exists());
        assert!(slots.join("kept_repo").exists());
        assert!(stamped.exists());
        assert_eq!(report.categories["actions"].deleted, 1);
        assert_eq!(report.categories["repositories"].deleted, 1);
    }

    #[test]
    fn the_bazel_tools_slot_stays_while_its_builtin_tree_exists() {
        let fixture = Fixture::new();
        let slots = fixture.store().join("external");
        fs::create_dir_all(&slots).unwrap();
        fs::create_dir_all(fixture.store().join("direct/locks")).unwrap();
        let builtins = fixture.store().join("builtins/trees");
        fs::create_dir_all(builtins.join(id(1))).unwrap();
        fs::write(builtins.join(id(1)).join("MODULE.bazel"), b"module()").unwrap();
        fs::write(builtins.join(format!("{}.json", id(1))), b"{}").unwrap();
        for (name, tree) in [("bazel_tools", 1), ("gone_tools", 2)] {
            std::os::unix::fs::symlink(
                crate::repository_slots::builtin_link_target(&id(tree)),
                slots.join(name),
            )
            .unwrap();
        }
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(slots.join("bazel_tools").is_dir());
        // A dangling one (its tree collected) goes like any other.
        assert!(fs::symlink_metadata(slots.join("gone_tools")).is_err());
    }

    #[test]
    fn sibling_names_stay_while_their_tree_exists() {
        let fixture = Fixture::new();
        let kept = fixture.direct_tree(1, &[], Some(3600));
        fixture.registry_tree(2, Some(3600));
        let direct = fixture.store().join("direct/trees");
        let registry = fixture.store().join("trees");
        std::os::unix::fs::symlink(id(1), direct.join("kept+")).unwrap();
        std::os::unix::fs::symlink(format!("../../trees/{}", id(2)), direct.join("module+"))
            .unwrap();
        std::os::unix::fs::symlink(id(3), direct.join("gone+")).unwrap();
        std::os::unix::fs::symlink(format!("../direct/trees/{}", id(4)), registry.join("gone+"))
            .unwrap();
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(kept.is_dir() && direct.join("kept+/sub/file").is_file());
        assert!(direct.join("module+/MODULE.bazel").is_file());
        assert!(fs::symlink_metadata(direct.join("gone+")).is_err());
        assert!(fs::symlink_metadata(registry.join("gone+")).is_err());
    }

    #[test]
    fn unreferenced_trees_go_after_the_recent_window() {
        let fixture = Fixture::new();
        let orphan = fixture.direct_tree(1, &[], Some(2 * DAY));
        let new_orphan = fixture.direct_tree(2, &[], Some(3600));
        let referenced = fixture.direct_tree(3, &[], Some(2 * DAY));
        fixture.pointer("spec", 3);
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(!orphan.exists());
        assert!(new_orphan.exists() && referenced.exists());
    }

    #[test]
    fn kept_trees_keep_the_trees_their_bytes_name() {
        let fixture = Fixture::new();
        let named = fixture.registry_tree(1, Some(30 * DAY));
        let unnamed = fixture.registry_tree(2, Some(30 * DAY));
        let old_named = fixture.direct_tree(3, &[], Some(30 * DAY));
        fixture.pointer("old", 3);
        let user = fixture.direct_tree(
            4,
            &[
                format!("trees/{}", id(1)),
                format!("direct/trees/{}", id(3)),
            ],
            Some(DAY / 2),
        );
        fixture.pointer("user", 4);
        fixture.collect(&policy(Budget::Off, None, Some(14)));
        assert!(user.exists() && named.exists() && old_named.exists());
        assert!(!unnamed.exists());
    }

    #[test]
    fn blobs_stay_while_an_entry_links_them() {
        let fixture = Fixture::new();
        let cas = fixture.cache().join("cas");
        fs::create_dir_all(&cas).unwrap();
        // Linked by a recently used entry: stays.
        let kept_entry = fixture.action(&id(1), 100, Some(3600));
        let linked = cas.join(format!("{}-555", id(1)));
        fs::hard_link(kept_entry.join("outputs/out"), &linked).unwrap();
        // Linked by an entry the age limit removes: goes with it.
        let old_entry = fixture.action(&id(2), 100, Some(90 * DAY));
        let orphaned = cas.join(format!("{}-555", id(2)));
        fs::hard_link(old_entry.join("outputs/out"), &orphaned).unwrap();
        // A distinct-inode copy nobody links, unused for 100 days: goes.
        let copy = cas.join(format!("{}-444.1", id(3)));
        fs::write(&copy, b"copy").unwrap();
        let report = fixture.collect(&policy(Budget::Off, Some(60), None));
        assert!(linked.exists() && kept_entry.exists());
        assert!(!old_entry.exists() && !orphaned.exists());
        assert!(!copy.exists());
        assert_eq!(report.categories["cas"].deleted, 2, "{report:?}");
        // Without an age limit an unlinked blob stays (the budget is off).
        let copy = cas.join(format!("{}-444.2", id(3)));
        fs::write(&copy, b"copy").unwrap();
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(copy.exists());
    }

    #[test]
    fn blobs_only_removed_entries_linked_go_by_the_entries_last_use() {
        let fixture = Fixture::new();
        let cas = fixture.cache().join("cas");
        fs::create_dir_all(&cas).unwrap();
        // Every blob was last linked 100 days ago (its ctime); the age limit
        // is 200 days.
        let old_entry = fixture.action(&id(1), 100, Some(300 * DAY));
        let removed_now = cas.join(format!("{}-555", id(1)));
        fs::hard_link(old_entry.join("outputs/out"), &removed_now).unwrap();
        // Left in the trash by an earlier collection: its blob's last use
        // went with it.
        let left = fixture.cache().join("gc/trash/1-0");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("out"), b"left").unwrap();
        let removed_earlier = cas.join(format!("{}-555", id(2)));
        fs::hard_link(left.join("out"), &removed_earlier).unwrap();
        // Unlinked all along, used 100 days ago: within the limit.
        let unlinked = cas.join(format!("{}-444", id(3)));
        fs::write(&unlinked, b"source").unwrap();
        fixture.collect(&policy(Budget::Off, Some(200), None));
        assert!(!old_entry.exists());
        assert!(fs::symlink_metadata(&removed_now).is_ok());
        assert!(fs::symlink_metadata(&removed_earlier).is_err());
        assert!(unlinked.exists());
    }

    #[test]
    fn abandoned_temporaries_and_deleted_worktrees_are_swept() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let old_work = cache.join("work/key-1-1");
        fs::create_dir_all(old_work.join("execroot")).unwrap();
        let new_work = cache.join("work/key-2-1");
        fs::create_dir_all(&new_work).unwrap();
        set_times(&new_work, fixture.now - 3600);
        let tmp = cache.join("cas/.tmp-x-1-2");
        fs::create_dir_all(tmp.parent().unwrap()).unwrap();
        fs::write(&tmp, b"partial").unwrap();
        // A read-only staging directory of a killed repository rule.
        let stage = fixture.store().join("direct/trees/.stage-abc");
        fs::create_dir_all(stage.join("ro")).unwrap();
        fs::write(stage.join("ro/file"), b"x").unwrap();
        fs::set_permissions(stage.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        // Worktrees: one deleted, one alive.
        let workspaces = tempfile::tempdir().unwrap();
        let alive = workspaces.path().join("alive");
        fs::create_dir_all(&alive).unwrap();
        let gone = workspaces.path().join("gone");
        let records = cache.join("gc/worktrees");
        fs::create_dir_all(&records).unwrap();
        for (name, path) in [("alive-1", &alive), ("gone-2", &gone)] {
            fs::create_dir_all(cache.join("worktrees").join(name).join("snapshots")).unwrap();
            fs::write(records.join(name), format!("{}\n", path.display())).unwrap();
        }
        // A state without a record (an older binary's, an explicit output
        // base): never removed, however old.
        let unrecorded = cache.join("worktrees/legacy-3");
        fs::create_dir_all(unrecorded.join("snapshots")).unwrap();
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(unrecorded.exists());
        assert!(!old_work.exists() && new_work.exists());
        assert!(!tmp.exists() && !stage.exists());
        assert!(cache.join("worktrees/alive-1").exists() && records.join("alive-1").exists());
        assert!(!cache.join("worktrees/gone-2").exists() && !records.join("gone-2").exists());
        assert!(list(&cache.join("gc/trash")).is_empty());
    }

    #[test]
    fn a_killed_collection_leaves_untrusted_leftovers_that_the_next_one_removes() {
        let fixture = Fixture::new();
        let store = fixture.store();
        // Killed after the pointer and manifest went: a tree nothing
        // trusts (no manifest), removed once old.
        let tree = fixture.direct_tree(1, &[], Some(30 * DAY));
        fs::remove_file(store.join(format!("direct/manifests/{}.json", id(1)))).unwrap();
        // Killed after the manifest of another went, its pointer left:
        // dangling, removed once old.
        let pointer = fixture.pointer("spec", 2);
        // Killed after a rename into the trash (read-only inside).
        let trash = fixture.cache().join("gc/trash/1-0");
        fs::create_dir_all(trash.join("outputs")).unwrap();
        fs::write(trash.join("outputs/out"), b"x").unwrap();
        fs::set_permissions(trash.join("outputs"), fs::Permissions::from_mode(0o555)).unwrap();
        fixture.collect(&policy(Budget::Off, None, None));
        assert!(!tree.exists() && !pointer.exists());
        assert!(list(&fixture.cache().join("gc/trash")).is_empty());
    }

    #[test]
    fn a_dry_run_removes_nothing_and_the_index_remembers_sizes() {
        let fixture = Fixture::new();
        let entry = fixture.action(&id(1), 1000, Some(90 * DAY));
        let tree = fixture.direct_tree(2, &[], Some(3600));
        fixture.pointer("spec", 2);
        let dry = fixture.run(
            &policy(Budget::Off, Some(60), None),
            Mode::Explicit { dry_run: true },
        );
        assert_eq!(dry.deleted_entries, 1);
        assert!(entry.exists());
        // An automatic run sizes, records the sizes, removes the old entry.
        let report = fixture.run(&policy(Budget::Off, Some(60), None), Mode::Automatic);
        assert!(report.sized && !entry.exists() && tree.exists());
        let index = Index::read(&fixture.cache().join("gc").join(INDEX));
        assert!(index.records.contains_key(&(3, id(2))));
        assert!(index.records.keys().all(|(code, _)| *code != 0));
        let stamp = fs::read_to_string(fixture.cache().join("gc/stamp")).unwrap();
        assert!(stamp.starts_with("bazel-rs cache gc 1\ntotal "), "{stamp}");
        assert!(!stamp.contains("pending"), "{stamp}");
    }
}
