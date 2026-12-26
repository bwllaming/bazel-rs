//! Garbage collection of the native cache (docs/CACHE_GC.md).
//!
//! Bazel 9.3 collects its disk cache (`--disk_cache`) when the server has
//! been idle for `--experimental_disk_cache_gc_idle_delay`, by size
//! (`--experimental_disk_cache_gc_max_size`) and by age
//! (`--experimental_disk_cache_gc_max_age`), least recently used first
//! (remote/disk/DiskCacheGarbageCollector.java,
//! DiskCacheGarbageCollectorIdleTask.java), and its repo contents cache by
//! age (`--repo_contents_cache_gc_max_age`, 14 days), under a cache-wide
//! lock that every command holds shared and the collector takes exclusively
//! without waiting, moving garbage into a trash directory that is emptied
//! afterwards (bazel/repository/cache/LocalRepoContentsCache.java:62-78,
//! 187-275).
//!
//! The native cache is all of these at once (action cache, CAS, repository
//! trees and downloads, test results, per-worktree state) and has no server:
//!
//! * every command holds a flock of the cache directory shared from the moment it knows
//!   its cache until it exits ([`install`]);
//! * at the end of a command ([`finish`]), when the last collection is at
//!   least the idle delay old, the collector takes the lock exclusively
//!   without waiting — only when no other bazel-rs process uses the cache —
//!   and collects (crate::cache_gc::collect), in bounded time;
//! * hits record when an entry was last used ([`note_used`],
//!   [`note_tree_used`]), at most once per [`Policy::recent`] per entry (once
//!   per command while the cache is under pressure), action and test marks
//!   at once, before the entry is relied on;
//! * every command registers as live (`gc/live/<pid>-<n>`, its start and
//!   resolution) before it takes the lock, so that a collection can run
//!   while others use the cache: when the exclusive lock is busy, action
//!   entries, test results and unlinked blobs that no live command can be
//!   using are removed concurrently (collect::collect_shared);
//! * above the hard ceiling (twice the budget) the window is no protection;
//! * `bazel-rs gc` collects now and reports what it freed.

pub mod collect;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `<cache>/gc`: everything the collector owns.
pub const GC_DIRECTORY: &str = "gc";
/// The time of the last collection (its modification time) and whether work
/// remains (plain text).
pub const STAMP: &str = "stamp";
/// The trash: what a collection removed, until it is deleted.
pub const TRASH: &str = "trash";
/// Last-use stamps of repository trees (`<kind>-<identity>`, empty files).
pub const USED: &str = "used";
/// Workspace records (`<state name>`: the canonical workspace path).
pub const WORKSPACES: &str = "worktrees";
/// Live commands: `<pid>-<n>`, each locked exclusively by its command
/// (`bazel-rs live 1`, its start, its resolution in seconds).
pub const LIVE: &str = "live";
/// Held shared while a command registers, exclusively while a concurrent
/// collection removes a batch: the live commands do not change meanwhile.
pub const ADMISSION: &str = "admission";
/// Held exclusively by the one concurrent collection.
pub const COLLECTOR: &str = "collector";
/// Present while the window holds more than the budget: commands mark
/// every entry they use once per command (resolution 0).
pub const PRESSURE: &str = "pressure";
/// Blobs a concurrent collection's trash emptying left unlinked, with the
/// last use the scan saw before.
pub const ORPHANS: &str = "orphans";
/// The hard ceiling is this many times the size budget.
pub const CEILING_FACTOR: u64 = 2;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// The default `--experimental_disk_cache_gc_max_age` (genuine: 0, off).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(60 * 24 * 60 * 60);
/// The default `--repo_contents_cache_gc_max_age` (as genuine, 14 days:
/// RepositoryOptions.java:75-85).
pub const DEFAULT_REPO_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The default idle delay: the least time between two automatic
/// collections (genuine: 5 minutes of server idleness).
pub const DEFAULT_IDLE_DELAY: Duration = Duration::from_secs(60 * 60);
/// The automatic size budget: 10% of what the cache's file system has
/// available plus the cache's own size, within these bounds.
pub const BUDGET_PERCENT: u64 = 10;
pub const BUDGET_FLOOR: u64 = 10 << 30;
pub const BUDGET_CAP: u64 = 64 << 30;

/// The garbage collection options (all commands, like genuine's).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcOptions {
    /// `--experimental_disk_cache_gc_max_size` (bytes; 0: no size limit).
    pub max_size: Option<u64>,
    /// `--experimental_disk_cache_gc_max_age` (zero: no age limit).
    pub max_age: Option<Duration>,
    /// `--experimental_disk_cache_gc_idle_delay`.
    pub idle_delay: Option<Duration>,
    /// `--repo_contents_cache_gc_max_age` (zero: only unreferenced trees).
    pub repo_max_age: Option<Duration>,
    /// `--repo_contents_cache_gc_idle_delay`.
    pub repo_idle_delay: Option<Duration>,
}

/// The option names [`GcOptions::set`] takes.
pub const OPTION_NAMES: [&str; 5] = [
    "experimental_disk_cache_gc_max_size",
    "experimental_disk_cache_gc_max_age",
    "experimental_disk_cache_gc_idle_delay",
    "repo_contents_cache_gc_max_age",
    "repo_contents_cache_gc_idle_delay",
];

impl GcOptions {
    /// Set option `name` (one of [`OPTION_NAMES`]) to `value`: the error is
    /// the converter's message (Converters.ByteSizeConverter,
    /// DurationConverter).
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        match name {
            "experimental_disk_cache_gc_max_size" => self.max_size = Some(parse_size(value)?),
            "experimental_disk_cache_gc_max_age" => self.max_age = Some(parse_duration(value)?),
            "experimental_disk_cache_gc_idle_delay" => {
                self.idle_delay = Some(parse_duration(value)?);
            }
            "repo_contents_cache_gc_max_age" => self.repo_max_age = Some(parse_duration(value)?),
            "repo_contents_cache_gc_idle_delay" => {
                self.repo_idle_delay = Some(parse_duration(value)?);
            }
            _ => return Err(format!("unknown garbage collection option {name}")),
        }
        Ok(())
    }
}

/// Converters.ByteSizeConverter: digits with an optional K, M, G or T
/// (powers of 1024).
pub fn parse_size(value: &str) -> Result<u64, String> {
    let invalid = || format!("Invalid size: {value}");
    let (digits, multiplier) = match value.as_bytes().last() {
        Some(b'K') => (&value[..value.len() - 1], 1u64 << 10),
        Some(b'M') => (&value[..value.len() - 1], 1 << 20),
        Some(b'G') => (&value[..value.len() - 1], 1 << 30),
        Some(b'T') => (&value[..value.len() - 1], 1 << 40),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let number: i64 = digits.parse().map_err(|_| invalid())?;
    let number = u64::try_from(number).map_err(|_| invalid())?;
    let bytes = number.checked_mul(multiplier).ok_or_else(invalid)?;
    i64::try_from(bytes).map_err(|_| invalid())?;
    Ok(bytes)
}

/// Converters.DurationConverter: `0`, or digits with d, h, m, s, ms or ns.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    if value == "0" {
        return Ok(Duration::ZERO);
    }
    let illegal = || format!("Illegal duration '{value}'.");
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(illegal)?;
    let (digits, unit) = value.split_at(split);
    if digits.is_empty() {
        return Err(illegal());
    }
    let number: i64 = digits.parse().map_err(|_| illegal())?;
    let number = u64::try_from(number).map_err(|_| illegal())?;
    let seconds = |factor: u64| {
        number
            .checked_mul(factor)
            .map(Duration::from_secs)
            .ok_or_else(illegal)
    };
    match unit {
        "d" => seconds(24 * 60 * 60),
        "h" => seconds(60 * 60),
        "m" => seconds(60),
        "s" => seconds(1),
        "ms" => Ok(Duration::from_millis(number)),
        "ns" => Ok(Duration::from_nanos(number)),
        _ => Err(illegal()),
    }
}

/// The size limit of a collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    /// No size limit.
    Off,
    /// At most this many bytes.
    Bytes(u64),
    /// [`automatic_budget`] of the cache's file system.
    Auto,
}

/// What a collection removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub budget: Budget,
    /// Entries unused for longer are removed (None: no age limit).
    pub max_age: Option<Duration>,
    /// Repository trees unused for longer are removed (None: only
    /// unreferenced ones).
    pub repo_max_age: Option<Duration>,
    /// The least time between two automatic collections.
    pub idle_delay: Duration,
    /// The resolution of last-use times: an entry's stamp is refreshed when
    /// it is older than this, and the size budget never removes an entry
    /// used more recently (it may have been used by the command that just
    /// ended).
    pub recent: Duration,
}

impl Policy {
    pub fn of(options: &GcOptions) -> Self {
        let nonzero = |duration: Duration| (!duration.is_zero()).then_some(duration);
        let max_age = nonzero(options.max_age.unwrap_or(DEFAULT_MAX_AGE));
        let repo_max_age = nonzero(options.repo_max_age.unwrap_or(DEFAULT_REPO_MAX_AGE));
        let budget = match options.max_size {
            None => Budget::Auto,
            Some(0) => Budget::Off,
            Some(bytes) => Budget::Bytes(bytes),
        };
        let idle_delay = match (options.idle_delay, options.repo_idle_delay) {
            (None, None) => DEFAULT_IDLE_DELAY,
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
        };
        // A quarter of the shortest age limit, between a minute and a day.
        let shortest = [max_age, repo_max_age]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(DAY * 4);
        let recent = (shortest / 4).clamp(Duration::from_secs(60), DAY);
        Self {
            budget,
            max_age,
            repo_max_age,
            idle_delay,
            recent,
        }
    }
}

/// The automatic size budget for a cache of `size` bytes on a file system
/// with `available` bytes free: 10% of both, between 10 and 64 GiB.
pub fn automatic_budget(available: u64, size: u64) -> u64 {
    automatic_limits(available, size, BUDGET_FLOOR).0
}

/// The automatic budget (10% of `available` plus `size`, between `floor`
/// and 64 GiB) and the automatic hard ceiling: twice the budget, or half
/// of what the cache could have (its size plus what its file system has
/// free), whichever is larger (docs/CACHE_GC.md, "The free-space
/// ceiling").
pub fn automatic_limits(available: u64, size: u64, floor: u64) -> (u64, u64) {
    let could_have = available.saturating_add(size);
    let budget = (could_have / 100 * BUDGET_PERCENT).clamp(floor.min(BUDGET_CAP), BUDGET_CAP);
    let ceiling = budget
        .saturating_mul(CEILING_FACTOR)
        .max(could_have / CEILING_SHARE);
    (budget, ceiling)
}

/// The automatic ceiling is at least `1 / CEILING_SHARE` of what the cache
/// could have.
pub const CEILING_SHARE: u64 = 2;

/// Whether automatic collection is switched off (`BAZEL_RS_CACHE_GC=off`).
fn automatic_disabled() -> bool {
    std::env::var("BAZEL_RS_CACHE_GC").is_ok_and(|value| value == "off" || value == "0")
}

/// This process's cache ([`install`]).
struct Installed {
    cache: PathBuf,
    /// The canonical cache root (tree roots are canonical).
    canonical: PathBuf,
    /// The shared lock (None: not held; the cache is not writable).
    lock: Mutex<Option<File>>,
    options: Mutex<Option<GcOptions>>,
    /// The canonical workspace and its state directory's name
    /// ([`record_workspace`]).
    workspace: Mutex<Option<(PathBuf, String)>>,
    /// Files whose access time is to be set (`true`: known to be older than
    /// the recent window).
    files: Mutex<Vec<(PathBuf, bool)>>,
    trees: Mutex<HashSet<PathBuf>>,
    /// [`Policy::recent`] in seconds (before the options are known: a day).
    recent: std::sync::atomic::AtomicU64,
    /// When the command registered (seconds since the epoch).
    started: i64,
    /// Whether `gc/pressure` existed then: marks at command resolution.
    pressure: bool,
    /// The live registration (its path and the locked file).
    live: Mutex<Option<(PathBuf, File)>>,
    /// The action and test keys this command hit while its marks are
    /// coarse (not under pressure): its collection keeps them.
    own: Mutex<HashSet<u64>>,
    /// Registered and locked (the cache existed at [`install`], or the
    /// command made it since, [`adopt`]).
    adopted: std::sync::atomic::AtomicBool,
    /// Held while [`adopt`] registers and locks.
    adopting: Mutex<()>,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// `<cache>/gc`.
pub fn directory(cache: &Path) -> PathBuf {
    cache.join(GC_DIRECTORY)
}

/// The cache lock: a flock of the cache directory itself, so that a command
/// creates nothing in a cache it does not write to (and no cache at all
/// when it fails before it needs one). A cache that does not exist yet
/// holds nothing to protect.
fn open_lock(cache: &Path) -> std::io::Result<File> {
    File::open(cache)
}

fn would_block(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::WouldBlock
}

/// Take `file` (the cache lock) shared. A collection holds it for a moment
/// (its removals are renames): a note only when the wait is long.
fn shared(cache: &Path, file: File) -> Option<File> {
    let started = std::time::Instant::now();
    loop {
        match fs2::FileExt::try_lock_shared(&file) {
            Ok(()) => return Some(file),
            Err(error) if would_block(&error) => {
                if started.elapsed() > Duration::from_secs(1) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    crate::note!(
        "bazel-rs: waiting for the garbage collection of {} to finish",
        cache.display()
    );
    fs2::FileExt::lock_shared(&file).ok().map(|()| file)
}

/// Open (creating) the lock file `path`.
pub(crate) fn open_lock_file(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// The resolution of a command's marks when the cache is not under
/// pressure: the coarsest recent window (a command's own window is at most
/// that, so its marks are at least that fine).
const NORMAL_RESOLUTION: i64 = 24 * 60 * 60;

/// Register this command as live (`gc/live/<pid>-<n>`, locked until the
/// process exits): its start and resolution, written under `gc/admission`
/// shared so that a concurrent collection's batch never sees it half
/// written or misses it. None when the cache cannot be written (then a
/// concurrent collection sees an unregistered user of the lock and stays
/// away).
fn register(cache: &Path, started: i64, pressure: bool) -> Option<(PathBuf, File)> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let gc = directory(cache);
    let live = gc.join(LIVE);
    fs::create_dir_all(&live).ok()?;
    let admission = open_lock_file(&gc.join(ADMISSION)).ok()?;
    // A collection holds it exclusively for a batch (50 ms): waited for,
    // with a note after a second; one stopped while holding it (SIGSTOP)
    // is given up on after a while: the command runs unregistered, and
    // concurrent collections stay away while it holds the cache lock.
    if !poll_lock(&admission, true, Some(cache), REGISTRATION_PATIENCE) {
        return None;
    }
    // Unlocked explicitly on every path (crate::file_lock): a collection
    // waits for it exclusively.
    let admission = crate::file_lock::Held::new(admission);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let name = format!(
        "{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let path = live.join(name);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    // Blocking for a moment at most: a collector outside the admission lock
    // only tries it (and never removes the file then).
    let registered = poll_lock(&file, false, None, REGISTRATION_PATIENCE) && {
        let resolution = if pressure { 0 } else { NORMAL_RESOLUTION };
        file.write_all(format!("bazel-rs live 1\n{started}\n{resolution}\n").as_bytes())
            .is_ok()
    };
    drop(admission);
    if !registered {
        let _ = fs::remove_file(&path);
        crate::file_lock::release(file);
        return None;
    }
    Some((path, file))
}

/// How long a command waits to register before it runs unregistered.
const REGISTRATION_PATIENCE: Duration = Duration::from_secs(10);

/// Take `file`'s flock (shared or exclusive), trying every 10 ms for at most
/// `patience`; with `note`, a note names that cache after a second.
pub(crate) fn poll_lock(
    file: &File,
    shared: bool,
    note: Option<&Path>,
    patience: Duration,
) -> bool {
    let started = std::time::Instant::now();
    let mut noted = false;
    loop {
        let taken = if shared {
            fs2::FileExt::try_lock_shared(file)
        } else {
            fs2::FileExt::try_lock_exclusive(file)
        };
        match taken {
            Ok(()) => return true,
            Err(error) if would_block(&error) => {}
            Err(_) => return false,
        }
        let waited = started.elapsed();
        if waited > patience {
            return false;
        }
        if let Some(cache) = note
            && !noted
            && waited > Duration::from_secs(1)
        {
            noted = true;
            crate::note!(
                "bazel-rs: waiting for the garbage collection of {} to admit this command",
                cache.display()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// End this command's registration.
fn unregister(installed: &Installed) {
    if let Some((path, file)) = installed
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        let _ = fs::remove_file(&path);
        // Released explicitly: closing alone leaves the lock held while a
        // child process forked meanwhile still has the descriptor (until it
        // execs), and the registration would look live
        // (crate::action::HeldLock, docs/CACHE_GC.md).
        let _ = fs2::FileExt::unlock(&file);
        drop(file);
    }
}

/// Make `cache` this process's cache: register as live, take its lock
/// shared (waiting, with a note, while a collection runs) and hold it until
/// the process exits. Called once by the CLI when it knows its cache. A
/// cache that does not exist yet is used without the lock.
pub fn install(cache: &Path) {
    let canonical = fs::canonicalize(cache).unwrap_or_else(|_| cache.to_path_buf());
    let started = now_secs();
    let exists = cache.is_dir();
    let pressure = exists && directory(cache).join(PRESSURE).exists();
    let live = if exists {
        register(cache, started, pressure)
    } else {
        None
    };
    let lock = open_lock(cache).ok().and_then(|file| shared(cache, file));
    let _ = INSTALLED.set(Installed {
        cache: cache.to_path_buf(),
        canonical,
        lock: Mutex::new(lock),
        options: Mutex::new(None),
        workspace: Mutex::new(None),
        files: Mutex::new(Vec::new()),
        trees: Mutex::new(HashSet::new()),
        recent: std::sync::atomic::AtomicU64::new(DAY.as_secs()),
        started,
        pressure,
        live: Mutex::new(live),
        own: Mutex::new(HashSet::new()),
        adopted: std::sync::atomic::AtomicBool::new(exists),
        adopting: Mutex::new(()),
    });
}

/// The command made its cache after [`install`] (its first write: the
/// repository store before a recording window, the action store): it
/// registers and takes the cache lock now, so that no other command's
/// collection takes what it makes (docs/CACHE_GC.md). Cheap once done.
pub fn adopt() {
    let Some(installed) = INSTALLED.get() else {
        return;
    };
    if installed.adopted.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    // Held until registered and locked: another thread that needs the
    // cache meanwhile waits rather than using it unregistered.
    let _adopting = installed
        .adopting
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if installed.adopted.load(std::sync::atomic::Ordering::Acquire) || !installed.cache.is_dir() {
        return;
    }
    let live = register(&installed.cache, installed.started, false);
    *installed
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = live;
    let lock = open_lock(&installed.cache)
        .ok()
        .and_then(|file| shared(&installed.cache, file));
    *installed
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = lock;
    installed
        .adopted
        .store(true, std::sync::atomic::Ordering::Release);
}

/// The options of this command: automatic collection follows them at its
/// end ([`finish`]). Commands that never set them never collect.
pub fn set_options(options: &GcOptions) {
    if let Some(installed) = INSTALLED.get() {
        installed.recent.store(
            Policy::of(options).recent.as_secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
        *installed
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(options.clone());
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

fn recent_secs(installed: &Installed) -> i64 {
    i64::try_from(installed.recent.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(i64::MAX)
}

/// The last use below which a hit marks its entry: the recent window, or
/// under pressure the command's start.
fn mark_threshold(installed: &Installed) -> i64 {
    if installed.pressure {
        installed.started
    } else {
        now_secs().saturating_sub(recent_secs(installed))
    }
}

/// This command used the entry whose manifest or status is `path`: kept by
/// its own collection. Under pressure its mark says so already.
fn note_own(installed: &Installed, path: &Path) {
    if installed.pressure {
        return;
    }
    if let Some(key) = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(collect::key_prefix)
    {
        installed
            .own
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
    }
}

/// A hit read `path` (an action's manifest), whose `metadata` it has, and
/// is about to rely on its entry: its access time is set now when it is
/// older than the recent window (under pressure: than the command's start),
/// so that a concurrent collection keeps the entry (docs/CACHE_GC.md, the
/// use protocol). Cheap: one comparison unless the time is old.
pub fn note_used(path: &Path, metadata: &fs::Metadata) {
    let Some(installed) = INSTALLED.get() else {
        return;
    };
    note_own(installed, path);
    let last = metadata.atime().max(metadata.mtime());
    if last >= mark_threshold(installed) {
        return;
    }
    let _ = touch(path, false);
}

/// This command uses the store blob `path` by its path (an embedded input,
/// a stored remote output): its access time is set once per command when
/// its last use or change is older than the command's start, so that a
/// concurrent collection, which removes an unlinked blob only while its
/// ctime is older than every live command's start, keeps it.
pub fn note_blob_used(path: &Path) {
    static MARKED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let Some(installed) = INSTALLED.get() else {
        return;
    };
    if !MARKED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf())
    {
        return;
    }
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.atime().max(metadata.mtime()).max(metadata.ctime()) < installed.started
    {
        let _ = touch(path, false);
    }
}

/// A test hit is about to rely on its result, whose status is `path`
/// ([`note_used`] for test results; the caller holds the test's lock).
pub fn note_test_used(path: &Path) {
    let Some(installed) = INSTALLED.get() else {
        return;
    };
    note_own(installed, path);
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.atime().max(metadata.mtime()) < mark_threshold(installed)
    {
        let _ = touch(path, false);
    }
}

/// A hit used `path` (a test result's status, a download): its access time
/// is set at the end of the command when it is older than the recent window.
pub fn note_used_path(path: &Path) {
    if let Some(installed) = INSTALLED.get() {
        installed
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), false));
    }
}

/// The command used the repository tree `root` (a published tree of the
/// store `<cache>/repositories`): its last-use stamp is refreshed at the end
/// of the command.
pub fn note_tree_used(root: &Path) {
    if let Some(installed) = INSTALLED.get() {
        let mut trees = installed
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !trees.contains(root) {
            trees.insert(root.to_path_buf());
        }
    }
}

/// The kind of a repository tree store, by its directory below the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TreeKind {
    /// `direct/trees`: repository rule publications.
    Direct,
    /// `trees`: registry modules.
    Registry,
    /// `git/trees`: Git sources.
    Git,
    /// `builtins/trees`: the embedded `bazel_tools`.
    Builtin,
}

impl TreeKind {
    pub const ALL: [Self; 4] = [Self::Direct, Self::Registry, Self::Git, Self::Builtin];

    pub fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Registry => "registry",
            Self::Git => "git",
            Self::Builtin => "builtin",
        }
    }

    /// The tree directory below the store.
    pub fn trees(self) -> &'static str {
        match self {
            Self::Direct => "direct/trees",
            Self::Registry => "trees",
            Self::Git => "git/trees",
            Self::Builtin => "builtins/trees",
        }
    }

    /// The manifest of tree `id` below the store.
    pub fn manifest(self, id: &str) -> String {
        match self {
            Self::Direct => format!("direct/manifests/{id}.json"),
            Self::Registry => format!("trees/{id}.json"),
            Self::Git => format!("git/manifests/{id}.json"),
            Self::Builtin => format!("builtins/trees/{id}.json"),
        }
    }

    /// The publication lock of tree `id` below the store (never removed).
    pub fn lock(self, id: &str) -> String {
        match self {
            Self::Direct => format!("direct/locks/{id}"),
            Self::Registry => format!("locks/{id}"),
            Self::Git => format!("git/locks/{id}"),
            Self::Builtin => format!("builtins/locks/{id}"),
        }
    }
}

/// The store, kind and identity of the tree whose root is `root`.
fn tree_of(store: &Path, root: &Path) -> Option<(TreeKind, String)> {
    let rest = root.strip_prefix(store).ok()?;
    let id = rest.file_name()?.to_str()?;
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let parent = rest.parent()?;
    TreeKind::ALL
        .into_iter()
        .find(|kind| parent == Path::new(kind.trees()))
        .map(|kind| (kind, id.to_owned()))
}

/// The last-use stamp of a tree.
pub fn tree_stamp(cache: &Path, kind: TreeKind, id: &str) -> PathBuf {
    directory(cache)
        .join(USED)
        .join(format!("{}-{id}", kind.name()))
}

/// Set `path`'s access time (and with `modified` its modification time) to
/// now.
fn touch(path: &Path, modified: bool) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_NOW, UTIME_OMIT};
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: UTIME_NOW,
    };
    let times = Timestamps {
        last_access: now,
        last_modification: if modified {
            now
        } else {
            Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            }
        },
    };
    rustix::fs::utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into)
}

/// Record the last uses noted so far ([`note_used`], [`note_tree_used`]).
fn flush(installed: &Installed) {
    let files = std::mem::take(
        &mut *installed
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let trees = std::mem::take(
        &mut *installed
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if files.is_empty() && trees.is_empty() {
        return;
    }
    let cutoff = now_secs().saturating_sub(recent_secs(installed));
    let old = |metadata: &fs::Metadata| metadata.atime().max(metadata.mtime()) < cutoff;
    let store = installed.cache.join("repositories");
    let canonical_store = installed.canonical.join("repositories");
    let used = directory(&installed.cache).join(USED);
    let mut stamps = Vec::new();
    for root in &trees {
        if let Some((kind, id)) = tree_of(&canonical_store, root).or_else(|| tree_of(&store, root))
        {
            stamps.push(tree_stamp(&installed.cache, kind, &id));
        }
    }
    stamps.sort();
    stamps.dedup();
    let work = |item: Work<'_>| match item {
        Work::File(path, known) => {
            if known || fs::symlink_metadata(path).is_ok_and(|metadata| old(&metadata)) {
                let _ = touch(path, false);
            }
        }
        Work::Stamp(path) => match fs::symlink_metadata(path) {
            Ok(metadata) if !old(&metadata) => {}
            Ok(_) => {
                let _ = touch(path, true);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let created = File::create(path).or_else(|_| {
                    fs::create_dir_all(&used)?;
                    File::create(path)
                });
                drop(created);
            }
            Err(_) => {}
        },
    };
    let items: Vec<Work<'_>> = files
        .iter()
        .map(|(path, known)| Work::File(path, *known))
        .chain(stamps.iter().map(|path| Work::Stamp(path)))
        .collect();
    parallel(&items, 8, |item| work(*item));
}

#[derive(Clone, Copy)]
enum Work<'a> {
    File(&'a Path, bool),
    Stamp(&'a Path),
}

/// Run `work` over `items` on up to `threads` threads (one below 256 items).
pub(crate) fn parallel<T: Sync>(items: &[T], threads: usize, work: impl Fn(&T) + Sync) {
    let threads = if items.len() < 256 {
        1
    } else {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .clamp(1, threads)
    };
    if threads == 1 {
        items.iter().for_each(work);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    work(item);
                }
            });
        }
    });
}

/// This command's workspace: at its end, when the workspace has a state
/// directory in the cache, `<cache>/gc/worktrees/<state name>` records its
/// canonical path, so that the state of a deleted worktree can be removed
/// ([`write_workspace_record`]).
pub fn record_workspace(workspace: &Path) {
    if let Some(installed) = INSTALLED.get() {
        let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let name = crate::worktree::state_name(workspace);
        *installed
            .workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((canonical, name));
    }
}

/// Write the workspace record when missing or different and the state
/// directory holds anything; its access time is the state's last use.
fn write_workspace_record(installed: &Installed) {
    let Some((canonical, name)) = installed
        .workspace
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    else {
        return;
    };
    let cache = &installed.cache;
    // The state directory this command used: the workspace's own, or an
    // explicit `--output_base`. One outside `<cache>/worktrees` is never
    // scanned (nothing to record); one inside it is recorded under its own
    // name, so the collector keeps it while its workspace exists.
    let worktrees = cache.join(crate::worktree::WORKTREES);
    let state = crate::worktree::state_directory(cache);
    let name = if state == worktrees.join(&name) {
        name
    } else {
        let parent = state.parent().map(Path::to_path_buf);
        let same = |a: &Path, b: &Path| {
            a == b
                || fs::canonicalize(a)
                    .ok()
                    .is_some_and(|a| fs::canonicalize(b).ok() == Some(a))
        };
        match (parent, state.file_name().and_then(|name| name.to_str())) {
            (Some(parent), Some(own)) if same(&parent, &worktrees) => own.to_owned(),
            _ => return,
        }
    };
    if !fs::read_dir(worktrees.join(&name)).is_ok_and(|mut entries| entries.next().is_some()) {
        return;
    }
    let records = directory(cache).join(WORKSPACES);
    let path = records.join(&name);
    let mut content = canonical.as_os_str().as_encoded_bytes().to_vec();
    content.push(b'\n');
    if fs::read(&path).is_ok_and(|existing| existing == content) {
        installed
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path, false));
        return;
    }
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(&records)?;
        let temporary = records.join(format!(".tmp-{name}-{}", std::process::id()));
        let mut file = File::create(&temporary)?;
        file.write_all(&content)?;
        drop(file);
        fs::rename(&temporary, &path)
    };
    let _ = write();
}

/// The stamp of the last collection.
pub(crate) struct Stamp {
    time: SystemTime,
    /// Whether work remains.
    pending: bool,
    /// What the cache held after it, and the budget it applied.
    total: Option<u64>,
    budget: Option<u64>,
    /// It was trimming the cache from above the hard ceiling down to the
    /// budget when its time ran out: the next one goes on.
    pub(crate) trimming: bool,
}

pub(crate) fn read_stamp(cache: &Path) -> Option<Stamp> {
    let path = directory(cache).join(STAMP);
    let metadata = fs::metadata(&path).ok()?;
    let bytes = fs::read(&path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' ')?.parse().ok())
    };
    Some(Stamp {
        time: metadata.modified().ok()?,
        pending: bytes.ends_with(b"pending\n"),
        total: value("total"),
        budget: value("budget"),
        trimming: text.lines().any(|line| line == "trimming"),
    })
}

/// When `cache` was created: its birth time (on Linux from `statx` itself:
/// std's `created()` fails on musl, the static release builds, whose std
/// reads metadata without statx), else (a file system without one) its
/// last change.
fn created(cache: &Path) -> Option<SystemTime> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        if let Ok(stat) = statx(CWD, cache, AtFlags::empty(), StatxFlags::BTIME)
            && stat.stx_mask & StatxFlags::BTIME.bits() != 0
            && let Ok(seconds) = u64::try_from(stat.stx_btime.tv_sec)
        {
            return Some(
                SystemTime::UNIX_EPOCH
                    + Duration::from_secs(seconds)
                    + Duration::from_nanos(u64::from(stat.stx_btime.tv_nsec)),
            );
        }
    }
    let metadata = fs::metadata(cache).ok()?;
    metadata.created().or_else(|_| metadata.modified()).ok()
}

/// Write the stamp of a collection that ended now: what the cache holds
/// and the budget (`total`, `budget` lines; earlier binaries only read the
/// last line, `pending` when work remains).
pub(crate) fn write_stamp(
    cache: &Path,
    pending: bool,
    total: u64,
    budget: Option<u64>,
    trimming: bool,
) {
    let directory = directory(cache);
    let temporary = directory.join(format!(".tmp-stamp-{}", std::process::id()));
    let mut text = format!("bazel-rs cache gc 1\ntotal {total}\n");
    if let Some(budget) = budget {
        text.push_str(&format!("budget {budget}\n"));
    }
    if trimming {
        text.push_str("trimming\n");
    }
    if pending {
        text.push_str("pending\n");
    }
    if fs::write(&temporary, text).is_ok() && fs::rename(&temporary, directory.join(STAMP)).is_err()
    {
        let _ = fs::remove_file(&temporary);
    }
}

/// One FLOCK line of `/proc/locks` (a holder, not a waiter).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LockLine {
    pid: u32,
    major: u32,
    minor: u32,
    ino: u64,
}

/// The FLOCK holders in `table` (`/proc/locks`):
/// `N: FLOCK  ADVISORY  READ  <pid> <maj>:<min>:<ino> 0 EOF` (major and
/// minor in hex); blocked waiters (`N: -> FLOCK ...`) excluded. The kernel
/// lists only the locks whose owner translates into the PID namespace of
/// the `/proc` mount (fs/locks.c, locks_show skips an owner
/// locks_translate_pid maps to 0), with that namespace's pid.
fn flock_lines(table: &str) -> Vec<LockLine> {
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(1) != Some(&"FLOCK") {
                return None;
            }
            let pid = fields.get(4)?.parse().ok()?;
            let mut id = fields.get(5)?.split(':');
            let major = u32::from_str_radix(id.next()?, 16).ok()?;
            let minor = u32::from_str_radix(id.next()?, 16).ok()?;
            let ino = id.next()?.parse().ok()?;
            Some(LockLine {
                pid,
                major,
                minor,
                ino,
            })
        })
        .collect()
}

/// Whether every process using `cache` takes part in the use protocol, so
/// that a collection may remove while they run: each holder of the cache
/// lock is this process or a live command `live` names (by pid), at least
/// one other holder is visible (the caller found the lock busy: an
/// invisible holder is another PID namespace's, another host's), and the
/// registration lock of each live command is visible (a command in another
/// PID namespace is not, and neither is its cache lock: refused). This
/// process must be in the initial PID namespace (one nested deeper does
/// not see the outer holders). The cache lock's device is read from this
/// process's own line (its st_dev can differ, a btrfs subvolume). Err: why
/// not.
pub(crate) fn protocol_holds(cache: &Path, live: &[Live]) -> Result<(), &'static str> {
    const UNKNOWN: &str = "other bazel-rs processes are using the cache, and collecting at the same time needs /proc/locks";
    const NESTED: &str = "other bazel-rs processes are using the cache, and this one runs in a nested PID namespace (container), which does not see them all";
    let status = fs::read_to_string("/proc/self/status").map_err(|_| UNKNOWN)?;
    if !in_initial_namespace(&status) {
        return Err(NESTED);
    }
    let ino = fs::metadata(cache).map_err(|_| UNKNOWN)?.ino();
    // The kernel serves the table about a page per read, each restarting
    // by position in its per-CPU lists: a lock released between two reads
    // shifts the lines after it, and one can be skipped. Several reads,
    // merged: a line seen once counts (an extra line can only refuse).
    let mut lines = HashSet::new();
    for _ in 0..3 {
        let table = fs::read_to_string("/proc/locks").map_err(|_| UNKNOWN)?;
        lines.extend(flock_lines(&table));
    }
    let lines: Vec<LockLine> = lines.into_iter().collect();
    protocol_holds_in(&lines, std::process::id(), ino, live)
}

/// Whether `/proc/self/status` (`status`) shows the initial PID namespace:
/// its `NSpid:` line lists one pid (one per nesting level otherwise; no
/// such line: unknown, not assumed).
fn in_initial_namespace(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .is_some_and(|pids| pids.split_whitespace().count() == 1)
}

fn protocol_holds_in(
    lines: &[LockLine],
    me: u32,
    ino: u64,
    live: &[Live],
) -> Result<(), &'static str> {
    const UNKNOWN: &str = "other bazel-rs processes are using the cache, and collecting at the same time needs /proc/locks";
    const OUTSIDE: &str = "a bazel-rs process outside the collection protocol (an earlier version?) is using the cache";
    const NAMESPACE: &str =
        "a bazel-rs process of another PID namespace (container) is using the cache";
    const HIDDEN: &str =
        "the other users of the cache are not visible (another PID namespace or host)";
    const UNOPENABLE: &str =
        "a registration of a command using the cache cannot be opened (another user's?)";
    let own = lines
        .iter()
        .find(|line| line.pid == me && line.ino == ino)
        .ok_or(UNKNOWN)?;
    let device = (own.major, own.minor);
    let mut pids = HashSet::new();
    for command in live {
        if command.unopenable {
            return Err(UNOPENABLE);
        }
        let (Some(pid), Some(registration)) = (command.pid, command.ino) else {
            return Err(NAMESPACE);
        };
        if !lines.iter().any(|line| {
            line.pid == pid && line.ino == registration && (line.major, line.minor) == device
        }) {
            return Err(NAMESPACE);
        }
        pids.insert(pid);
    }
    let others: Vec<&LockLine> = lines
        .iter()
        .filter(|line| line.ino == ino && (line.major, line.minor) == device && line.pid != me)
        .collect();
    if others.is_empty() {
        return Err(HIDDEN);
    }
    if others.iter().any(|line| !pids.contains(&line.pid)) {
        return Err(OUTSIDE);
    }
    Ok(())
}

/// A live command's registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Live {
    /// Its pid (the first part of its name; None: not readable).
    pub(crate) pid: Option<u32>,
    /// The registration file's inode, on which its lock is.
    pub(crate) ino: Option<u64>,
    pub(crate) start: i64,
    pub(crate) resolution: i64,
    /// The registration could not be opened (another user's?).
    pub(crate) unopenable: bool,
}

/// How [`live_commands`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    /// Outside the admission lock: nothing is removed.
    Peek,
    /// Under the admission lock held exclusively: registrations whose lock
    /// is free are removed.
    Admitted,
    /// Also under the cache lock held exclusively (no command uses the
    /// cache): one that cannot be opened is removed too.
    Exclusive,
}

/// The live commands of `cache`. A registration whose lock is free belongs
/// to a process that is gone — or, outside the admission lock, to one
/// between creating it and locking it, which has used nothing yet: either
/// way it is no live command, and it is removed only with
/// `admitted` (the admission lock held exclusively: no registration is
/// being written). One that cannot be read counts as started at the epoch
/// with no resolution (it protects everything).
pub(crate) fn live_commands(cache: &Path, listing: Listing) -> Vec<Live> {
    let live = directory(cache).join(LIVE);
    let mut commands = Vec::new();
    let Ok(entries) = fs::read_dir(&live) else {
        return commands;
    };
    let unreadable = |pid| Live {
        pid,
        ino: None,
        start: 0,
        resolution: i64::MAX / 2,
        unopenable: false,
    };
    let gone = |error: &std::io::Error| error.kind() == ErrorKind::NotFound;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let pid = name
            .split('-')
            .next()
            .and_then(|pid| pid.parse::<u32>().ok());
        let path = entry.path();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if gone(&error) => continue,
            Err(_) if listing == Listing::Exclusive => {
                let _ = fs::remove_file(&path);
                continue;
            }
            Err(_) => {
                commands.push(Live {
                    unopenable: true,
                    ..unreadable(pid)
                });
                continue;
            }
        };
        if fs2::FileExt::try_lock_exclusive(&file).is_ok() {
            if listing != Listing::Peek {
                let _ = fs::remove_file(&path);
            }
            // (Unlocked explicitly: a Peek leaves the file to its command,
            // which must find it free; crate::file_lock.)
            crate::file_lock::release(file);
            continue;
        }
        let ino = file.metadata().ok().map(|metadata| metadata.ino());
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut lines = text.lines();
        let parsed = (lines.next() == Some("bazel-rs live 1"))
            .then(|| {
                let start = lines.next()?.parse::<i64>().ok()?;
                let resolution = lines.next()?.parse::<i64>().ok()?;
                Some((start, resolution))
            })
            .flatten();
        commands.push(match parsed {
            Some((start, resolution)) => Live {
                pid,
                ino,
                start,
                resolution,
                unopenable: false,
            },
            None => Live {
                ino,
                ..unreadable(pid)
            },
        });
    }
    commands
}

/// The end of a command: record the last uses noted, then — when the command
/// set its options, automatic collection is on and the last collection is
/// at least the idle delay old (or left work) — collect without waiting for
/// anyone, in bounded time: under the exclusive lock when no other bazel-rs
/// process uses the cache, else concurrently where that is safe. `collect`
/// false (a `run` about to exec its target) only records.
pub fn finish(collect: bool) {
    let Some(installed) = INSTALLED.get() else {
        return;
    };
    write_workspace_record(installed);
    flush(installed);
    if collect && !automatic_disabled() {
        collect_at_end(installed);
    }
    unregister(installed);
}

/// Why a due automatic collection did not run.
fn skipped_note(installed: &Installed, budget: Option<u64>, reason: &str) {
    let stamp = read_stamp(&installed.cache);
    let measured = stamp.as_ref().and_then(|stamp| stamp.total);
    let budget = budget.or(stamp.as_ref().and_then(|stamp| stamp.budget));
    // Quiet while the cache is known to be within its budget.
    let over = match (measured, budget) {
        (Some(total), Some(budget)) => total > budget,
        _ => true,
    };
    if !over && std::env::var_os("BAZEL_RS_CACHE_GC_TIMING").is_none() {
        return;
    }
    let mut detail = Vec::new();
    if let Some(total) = measured {
        detail.push(format!("last measured {}", display_bytes(total)));
    }
    if let Some(budget) = budget {
        detail.push(format!("budget {}", display_bytes(budget)));
    }
    crate::note!(
        "bazel-rs: cache garbage collection of {} skipped: {reason}{}",
        installed.cache.display(),
        if detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", detail.join(", "))
        }
    );
}

/// What this command used, for its collection.
fn own(installed: &Installed) -> collect::Own {
    collect::Own {
        start: installed.started,
        keys: std::mem::take(
            &mut *installed
                .own
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
    }
}

fn collect_at_end(installed: &Installed) {
    let Some(options) = installed
        .options
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    else {
        return;
    };
    let policy = Policy::of(&options);
    // The last collection; a cache never collected counts from its
    // creation (a new cache is not collected at once).
    let (last, pending) = match read_stamp(&installed.cache) {
        Some(stamp) => (stamp.time, stamp.pending),
        None => match created(&installed.cache) {
            Some(created) => (created, false),
            None => return,
        },
    };
    if !pending
        && SystemTime::now()
            .duration_since(last)
            .is_ok_and(|age| age < policy.idle_delay)
    {
        return;
    }
    // Our shared lock goes (the command is over); the exclusive one is
    // taken only when no other process holds the lock.
    let held = installed
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some(held) = held else {
        return;
    };
    // Released explicitly (see unregister): a child forked meanwhile would
    // otherwise keep our shared lock and the exclusive try below fail.
    let _ = fs2::FileExt::unlock(&held);
    drop(held);
    // This command uses nothing any more: it is no live command of the
    // collection.
    unregister(installed);
    let Ok(lock) = open_lock(&installed.cache) else {
        return;
    };
    let explicit_budget = match policy.budget {
        Budget::Bytes(bytes) => Some(bytes),
        _ => None,
    };
    let report = if fs2::FileExt::try_lock_exclusive(&lock).is_ok() {
        // Background priority for what remains of this process.
        let _ = rustix::process::setpriority_process(None, 10);
        collect::collect_automatic(&installed.cache, &policy, lock, &own(installed))
    } else {
        // Others use the cache. Shared again (a collection or `gc` holding
        // it exclusively: nothing to do now), then concurrently, when every
        // user takes part in the protocol and no other concurrent
        // collection runs.
        if fs2::FileExt::try_lock_shared(&lock).is_err() {
            return;
        }
        let Ok(collector) = open_lock_file(&directory(&installed.cache).join(COLLECTOR)) else {
            crate::file_lock::release(lock);
            return;
        };
        if fs2::FileExt::try_lock_exclusive(&collector).is_err() {
            crate::file_lock::release(lock);
            return;
        }
        if let Err(reason) = protocol_holds(
            &installed.cache,
            &live_commands(&installed.cache, Listing::Peek),
        ) {
            // (Both unlocked explicitly, crate::file_lock.)
            crate::file_lock::release(collector);
            crate::file_lock::release(lock);
            skipped_note(installed, explicit_budget, reason);
            return;
        }
        let _ = rustix::process::setpriority_process(None, 10);
        collect::collect_shared(&installed.cache, &policy, lock, collector, &own(installed))
    };
    if let Some(line) = report.automatic_line() {
        crate::note!("bazel-rs: cache garbage collection: {line}");
    }
    if std::env::var_os("BAZEL_RS_CACHE_GC_TIMING").is_some() {
        crate::note!(
            "bazel-rs: cache garbage collection: {} ({})",
            report.summary(),
            report.phase_summary()
        );
    }
}

/// `bazel-rs gc`: collect `cache` now under `options`, waiting for the
/// processes that use it; `dry_run` reports without removing anything.
pub fn collect_now(cache: &Path, options: &GcOptions, dry_run: bool) -> collect::Report {
    let policy = Policy::of(options);
    let lock = match open_lock(cache) {
        Ok(lock) => lock,
        Err(_) => {
            return collect::collect(cache, &policy, collect::Mode::Explicit { dry_run }, None);
        }
    };
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if would_block(&error) {
            crate::note!(
                "bazel-rs: waiting for the other bazel-rs processes using {} to finish",
                cache.display()
            );
        }
        let _ = fs2::FileExt::lock_exclusive(&lock);
    }
    collect::collect(
        cache,
        &policy,
        collect::Mode::Explicit { dry_run },
        Some(lock),
    )
}

/// Bytes for people: `1.5 GiB`, `12.0 MiB`, `512 B`.
pub fn display_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[allow(clippy::cast_precision_loss)]
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations_parse_like_bazel() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("123"), Ok(123));
        assert_eq!(parse_size("2K"), Ok(2048));
        assert_eq!(parse_size("3G"), Ok(3 << 30));
        assert_eq!(parse_size("1T"), Ok(1 << 40));
        for bad in ["", "G", "1g", "1.5G", "-1", "1KB", "99999999999999999999"] {
            assert_eq!(
                parse_size(bad),
                Err(format!("Invalid size: {bad}")),
                "{bad}"
            );
        }
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("14d"), Ok(DAY * 14));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("10ms"), Ok(Duration::from_millis(10)));
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        for bad in ["", "d", "1", "1x", "1.5h", "-1d", "1 d"] {
            assert_eq!(
                parse_duration(bad),
                Err(format!("Illegal duration '{bad}'.")),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_default_policy_and_its_resolution() {
        let policy = Policy::of(&GcOptions::default());
        assert_eq!(policy.budget, Budget::Auto);
        assert_eq!(policy.max_age, Some(DEFAULT_MAX_AGE));
        assert_eq!(policy.repo_max_age, Some(DEFAULT_REPO_MAX_AGE));
        assert_eq!(policy.idle_delay, DEFAULT_IDLE_DELAY);
        assert_eq!(policy.recent, DAY);
        let mut options = GcOptions::default();
        for (name, value) in [
            ("experimental_disk_cache_gc_max_size", "0"),
            ("experimental_disk_cache_gc_max_age", "0"),
            ("repo_contents_cache_gc_max_age", "1h"),
            ("experimental_disk_cache_gc_idle_delay", "5m"),
            ("repo_contents_cache_gc_idle_delay", "1m"),
        ] {
            options.set(name, value).unwrap();
        }
        let policy = Policy::of(&options);
        assert_eq!(policy.budget, Budget::Off);
        assert_eq!(policy.max_age, None);
        assert_eq!(policy.repo_max_age, Some(Duration::from_secs(3600)));
        assert_eq!(policy.idle_delay, Duration::from_secs(60));
        assert_eq!(policy.recent, Duration::from_secs(900));
        assert_eq!(automatic_budget(0, 0), BUDGET_FLOOR);
        assert_eq!(automatic_budget(3 << 40, 30 << 30), BUDGET_CAP);
        assert_eq!(automatic_budget(150 << 30, 50 << 30), 20 << 30);
        // The free-space ceiling: half of what the cache could have, at
        // least twice the budget.
        const GIB: u64 = 1 << 30;
        // The CI runners: 350 GiB free plus cache: budget 35, ceiling 175.
        let (budget, ceiling) = automatic_limits(250 * GIB, 100 * GIB, BUDGET_FLOOR);
        assert_eq!((budget, ceiling), (35 * GIB, 175 * GIB));
        // A big disk: the budget at its cap, the ceiling half of it all.
        assert_eq!(
            automatic_limits(3 << 40, 30 * GIB, BUDGET_FLOOR),
            (BUDGET_CAP, ((3 << 40) + 30 * GIB) / 2)
        );
        // A tiny disk: the budget at its floor, twice it is more than half.
        assert_eq!(
            automatic_limits(20 * GIB, 10 * GIB, BUDGET_FLOOR),
            (10 * GIB, 20 * GIB)
        );
        // No free space reported: half the cache, or twice the budget.
        assert_eq!(
            automatic_limits(0, 300 * GIB, BUDGET_FLOOR),
            (30 * GIB, 150 * GIB)
        );
    }

    #[test]
    fn tree_roots_name_their_stamps() {
        let store = Path::new("/c/repositories");
        let id = "a".repeat(64);
        assert_eq!(
            tree_of(store, &store.join("direct/trees").join(&id)),
            Some((TreeKind::Direct, id.clone()))
        );
        assert_eq!(
            tree_of(store, &store.join("trees").join(&id)),
            Some((TreeKind::Registry, id.clone()))
        );
        assert_eq!(
            tree_of(store, &store.join("git/trees").join(&id)),
            Some((TreeKind::Git, id.clone()))
        );
        assert_eq!(tree_of(store, &store.join("external").join(&id)), None);
        assert_eq!(tree_of(store, &store.join("direct/trees/short")), None);
        assert_eq!(
            tree_stamp(Path::new("/c"), TreeKind::Direct, &id),
            PathBuf::from(format!("/c/gc/used/direct-{id}"))
        );
    }

    #[test]
    fn every_holder_of_the_cache_lock_must_be_a_live_command() {
        let table = "1: FLOCK  ADVISORY  READ  100 00:3f:7 0 EOF\n\
                     2: FLOCK  ADVISORY  READ  101 00:3f:7 0 EOF\n\
                     2: -> FLOCK  ADVISORY  WRITE 102 00:3f:7 0 EOF\n\
                     3: FLOCK  ADVISORY  WRITE 101 00:3f:9 0 EOF\n\
                     4: POSIX  ADVISORY  READ  104 00:3f:7 0 EOF\n\
                     5: FLOCK  ADVISORY  READ  105 fc:00:7 0 EOF\n";
        let lines = flock_lines(table);
        assert_eq!(lines.len(), 4);
        let live = |pid: u32, ino: u64| Live {
            pid: Some(pid),
            ino: Some(ino),
            start: 0,
            resolution: 0,
            unopenable: false,
        };
        // 100 is this process; 101 is registered (its registration lock on
        // inode 9 is visible); the waiter and the POSIX lock do not count;
        // 105's lock is another device's inode 7.
        assert_eq!(protocol_holds_in(&lines, 100, 7, &[live(101, 9)]), Ok(()));
        // 101 unregistered: outside the protocol, whatever else is live.
        assert!(
            protocol_holds_in(&lines, 100, 7, &[])
                .unwrap_err()
                .contains("outside the collection protocol")
        );
        // A registration whose own lock is not visible (another PID
        // namespace) cancels nothing: refused.
        assert!(
            protocol_holds_in(&lines, 100, 7, &[live(101, 9), live(300, 11)])
                .unwrap_err()
                .contains("another PID namespace")
        );
        // Without this process's own line nothing is known.
        assert!(
            protocol_holds_in(&lines, 99, 7, &[live(101, 9)])
                .unwrap_err()
                .contains("/proc/locks")
        );
        // Only this process visible on the busy cache lock: the others are
        // hidden.
        let alone = flock_lines("1: FLOCK  ADVISORY  READ  100 00:3f:7 0 EOF\n");
        assert!(
            protocol_holds_in(&alone, 100, 7, &[])
                .unwrap_err()
                .contains("not visible")
        );
        // A registration that cannot be opened: named as such.
        let unopenable = Live {
            unopenable: true,
            ..live(101, 9)
        };
        assert!(
            protocol_holds_in(&lines, 100, 7, &[unopenable])
                .unwrap_err()
                .contains("cannot be opened")
        );
    }

    #[test]
    fn several_reads_of_the_lock_table_are_merged() {
        // Two reads of a table that shifted between them (a lock released
        // before the second page): the first misses 102's line, the
        // second has it. Merged, the unregistered holder is found.
        let first = "1: FLOCK  ADVISORY  READ  100 00:3f:7 0 EOF\n\
                     2: FLOCK  ADVISORY  WRITE 101 00:3f:9 0 EOF\n\
                     3: FLOCK  ADVISORY  READ  101 00:3f:7 0 EOF\n";
        let second = "1: FLOCK  ADVISORY  READ  100 00:3f:7 0 EOF\n\
                      2: FLOCK  ADVISORY  READ  102 00:3f:7 0 EOF\n";
        let registered = [Live {
            pid: Some(101),
            ino: Some(9),
            start: 0,
            resolution: 0,
            unopenable: false,
        }];
        assert_eq!(
            protocol_holds_in(&flock_lines(first), 100, 7, &registered),
            Ok(())
        );
        let merged: Vec<LockLine> = flock_lines(first)
            .into_iter()
            .chain(flock_lines(second))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        assert!(
            protocol_holds_in(&merged, 100, 7, &registered)
                .unwrap_err()
                .contains("outside the collection protocol")
        );
    }

    #[test]
    fn only_the_initial_pid_namespace_sees_every_holder() {
        assert!(in_initial_namespace("Name:\tx\nNSpid:\t4242\n"));
        assert!(!in_initial_namespace("Name:\tx\nNSpid:\t4242\t17\n"));
        assert!(!in_initial_namespace("Name:\tx\n"));
    }

    /// The cache's birth, not its last change: a new top-level entry must
    /// not postpone the first collection (std's `created()` fails on musl,
    /// so this reads statx itself).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cache_is_created_at_its_birth_not_its_last_change() {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        let cache = tempfile::tempdir().unwrap();
        let born = statx(CWD, cache.path(), AtFlags::empty(), StatxFlags::BTIME).unwrap();
        let later = SystemTime::now() + Duration::from_secs(86400);
        fs::File::open(cache.path())
            .unwrap()
            .set_modified(later)
            .unwrap();
        let created = created(cache.path()).unwrap();
        if born.stx_mask & StatxFlags::BTIME.bits() == 0 {
            // A file system without birth times: its last change.
            assert_eq!(created, later);
        } else {
            assert!(created < SystemTime::now() + Duration::from_secs(60));
        }
    }

    #[test]
    fn live_commands_are_read_and_stale_ones_removed_only_when_admitted() {
        let cache = tempfile::tempdir().unwrap();
        let live = directory(cache.path()).join(LIVE);
        fs::create_dir_all(&live).unwrap();
        let held = File::create(live.join("1-a")).unwrap();
        fs::write(live.join("1-a"), "bazel-rs live 1\n1000\n86400\n").unwrap();
        fs2::FileExt::lock_exclusive(&held).unwrap();
        let ino = held.metadata().unwrap().ino();
        fs::write(live.join("2-b"), "bazel-rs live 1\n2000\n0\n").unwrap();
        let first = Live {
            pid: Some(1),
            ino: Some(ino),
            start: 1000,
            resolution: 86400,
            unopenable: false,
        };
        // Not admitted: a free registration is no live command, and stays.
        assert_eq!(
            live_commands(cache.path(), Listing::Peek),
            vec![first.clone()]
        );
        assert!(live.join("2-b").exists());
        assert_eq!(
            live_commands(cache.path(), Listing::Admitted),
            vec![first.clone()]
        );
        assert!(!live.join("2-b").exists());
        // Registration: start, resolution, locked until unregistered.
        let (path, file) = register(cache.path(), 3000, true).unwrap();
        let mut commands = live_commands(cache.path(), Listing::Admitted);
        commands.sort_by_key(|command| command.start);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1].pid, Some(std::process::id()));
        assert_eq!((commands[1].start, commands[1].resolution), (3000, 0));
        // As unregister does: an explicit release (a child another test
        // thread forks meanwhile shares the descriptor until it execs).
        fs2::FileExt::unlock(&file).unwrap();
        drop(file);
        assert!(path.exists());
        assert_eq!(live_commands(cache.path(), Listing::Admitted), vec![first]);
        assert!(!path.exists());
    }

    #[test]
    fn display_bytes_reads_like_bazel() {
        assert_eq!(display_bytes(0), "0 B");
        assert_eq!(display_bytes(1536), "1.5 KiB");
        assert_eq!(display_bytes(3 << 30), "3.0 GiB");
    }
}
