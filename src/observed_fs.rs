//! Recording filesystem and environment facade for the analysis snapshot
//! (L2-W3 of the persistent-snapshot program, PLAN-L2 §1b).
//!
//! Loading, module resolution and analysis read the filesystem and the
//! environment only through these functions (`tests/observed_fs_discipline.rs`
//! enforces it). Each function performs exactly the system call of the `std`
//! function it replaces and returns that result unchanged.
//!
//! While the process-global recording window is open (`BAZEL_RS_SNAPSHOT=record`,
//! crate::snapshot::record) a call also records `(op, path) -> outcome`: the
//! value the caller actually used (a READ's SHA-256 of the bytes read, a
//! projected directory listing, a file type, a canonical path), so a later run
//! can re-validate every input of planning without running it (§1c,
//! crate::snapshot::validate). Outside the window every function costs one
//! relaxed atomic load on top of the `std` call; nothing is allocated.
//!
//! Semantic records complete the filesystem ones: REPO records (a repository
//! tree whose integrity the run verified, with the lstat key of every entry —
//! INTEGRITY), ENV digests (never values) and TAINTs: conditions under which a
//! run must never be saved (network, executed non-local repository rules,
//! printing local ones, evaluated extensions, pending lockfile writes, symlink
//! hops into live repository roots, build-info callbacks, `map_each` over tree
//! artifacts, errors, and Unstable — the same `(op, path)` observed with two
//! outcomes, or a file that changed while it was read). Local repository rules
//! execute on every run; their executions become replay records instead
//! (crate::snapshot::replay).
//!
//! The recorder is sharded by path hash so the parallel loading workers never
//! contend on one lock; every path is stored once (interned) with the list of
//! its observations.
//!
//! **Frames (W6R).** Phase-1 prefetch and pattern-loading workers load
//! packages the build may never commit, and fill invocation-wide memos the
//! coordinator hits later. What they observe must reach the recording
//! exactly where the sequential engine (one loading thread) would have
//! observed it, never earlier and never not at all. So a thread records
//! into the innermost open frame instead of the recorder:
//! * a load unit's frame ([`unit_scope`]) is committed by the coordinator
//!   with the unit ([`commit`]) and dropped with an unused or aborted one;
//! * an attached capture ([`capture`]) keeps what a memo's miss observed
//!   with the memo entry ([`Captured`]) and hands it to the enclosing frame
//!   (or the recorder); every hit of the entry replays it ([`replay`]);
//! * a detached capture ([`capture_detached`]) keeps a warm-reuse probe's
//!   observations with its publication only, replayed when the published
//!   root begins to count for the sequential engine;
//! * a discard frame ([`discard`]) drops what a coordinator-side hint
//!   observes.
//!
//! The recorder is a set keyed by (path, op): the first outcome wins and a
//! second one makes the run Unstable, so neither the order nor the time of
//! a merge matters — only which events are merged. A rule follows: a
//! memo a worker can fill and whose hit skips the miss path's
//! observations must carry a [`Captured`] (docs/ANALYSIS_SNAPSHOT_RECORDING.md,
//! "Recording with phase-1 prefetch").

use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The racy window (`digest_memo::RACY_MARGIN`, `repository_store::RACY_MARGIN`):
/// a file whose mtime or ctime is younger than this relative to the window
/// start could still be rewritten without changing its stat key, so it is
/// re-validated by content until a later check settles it.
pub const RACY_MARGIN_NS: i64 = 2_000_000_000;

/// Marker paths stat'ed when the window opens and closes, so a syscall trace
/// can bracket the window (scripts/snapshot_fs_audit.py). They never exist.
pub const MARKER_OPEN: &str = "/.bazel-rs-snapshot-marker/window-open";
pub const MARKER_CLOSE: &str = "/.bazel-rs-snapshot-marker/window-close";
/// Marker paths bracketing, on the executing thread, work whose filesystem
/// accesses need no record because it taints the run anyway, is replayed
/// and compared instead (a repository rule or module extension executing,
/// [`tainted_section`]; local repository rules, crate::snapshot::replay),
/// or — a non-local repository rule whose publication the warm probe
/// re-reads after it (crate::repository_store, [`reprobes_executions`]) —
/// stands as the reuse of that publication the next run would make: the
/// syscall audit skips that thread's calls between them.
pub const MARKER_TAINTED_BEGIN: &str = "/.bazel-rs-snapshot-marker/tainted-begin";
pub const MARKER_TAINTED_END: &str = "/.bazel-rs-snapshot-marker/tainted-end";

const SHARDS: usize = 64;
/// Distinct details kept per taint kind (the dump lists them all; the
/// stderr summary the first few).
const TAINT_DETAILS: usize = 1000;

static RECORDING: AtomicBool = AtomicBool::new(false);
static RECORDER: OnceLock<Recorder> = OnceLock::new();
/// The window is a verify shadow ([`mark_shadow_window`]).
static SHADOW: AtomicBool = AtomicBool::new(false);
/// A tree's INTEGRITY record keeps only what the per-tree policy keeps
/// ([`keep_per_tree_entries`]).
static PER_TREE_ENTRIES: AtomicBool = AtomicBool::new(false);

/// Record of each verified repository tree only the INTEGRITY entries the
/// per-tree policy saves (its root, manifest and directories,
/// crate::snapshot::validate::is_per_tree_entry) and its symlinks (which
/// decide the observations it keeps below a tree), not one per file: for a
/// window whose recording is saved under that policy and read by nothing
/// else (an aquery snapshot's, crate::cquery_state; ~/code's
/// kind(cc_.*) universe walks 453k entries, 68k saved).
pub fn keep_per_tree_entries() {
    PER_TREE_ENTRIES.store(true, Ordering::SeqCst);
}

thread_local! {
    static PRIVATE_RECORDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A thread-private proof recording. A stateless facade routes every event to
/// this thread's frame; its lifetime is static, but no proof data is retained
/// globally. Nested memo captures stay inside the private frame. No worker may
/// be spawned by the proof closure.
pub(crate) fn record_private<R>(f: impl FnOnce() -> R) -> (R, Recording) {
    struct Scope(bool);
    impl Drop for Scope {
        fn drop(&mut self) {
            PRIVATE_RECORDING.with(|flag| flag.set(self.0));
        }
    }
    let scope = Scope(PRIVATE_RECORDING.with(|flag| flag.replace(true)));
    let frame = FrameGuard::open().expect("private recording is active");
    let value = f();
    let events = frame.close();
    drop(scope);
    let recorder = Recorder::new(0);
    recorder.apply_events_private(events);
    let mut recording = recorder.take();
    // The facade has no per-proof start time. Revalidate all content, including
    // memo answers, rather than granting any stat-only trust to a proof.
    for (_, observation) in &mut recording.observations {
        match &mut observation.outcome {
            Outcome::Read { racy, .. } | Outcome::Listing { racy, .. } => *racy = true,
            _ => {}
        }
    }
    for repository in &mut recording.repositories {
        for entry in &mut repository.entries {
            entry.racy = true;
        }
    }
    (value, recording)
}

#[cfg(test)]
thread_local! {
    /// Unit tests: a window of this thread only ([`tests_support::record_this_thread`]),
    /// so a test records without opening the process-global window other
    /// tests would see.
    static THREAD_RECORDER: std::cell::Cell<Option<&'static Recorder>> =
        const { std::cell::Cell::new(None) };
}

/// The recorder while the window is open.
#[inline]
fn active() -> Option<&'static Recorder> {
    if PRIVATE_RECORDING.with(std::cell::Cell::get) {
        static FACADE: OnceLock<Recorder> = OnceLock::new();
        return Some(FACADE.get_or_init(|| {
            let mut recorder = Recorder::new(0);
            recorder.framed = true;
            recorder
        }));
    }
    #[cfg(test)]
    if let Some(recorder) = THREAD_RECORDER.with(std::cell::Cell::get) {
        return Some(recorder);
    }
    if RECORDING.load(Ordering::Relaxed) {
        RECORDER.get()
    } else {
        None
    }
}

/// The window is the shadow of a snapshot hit (crate::snapshot::verify): the
/// full analysis is compared with the hit, so a repository rule it executes
/// is a difference in itself (the hit executed none) and always taints —
/// never re-probed ([`reprobes_executions`]).
pub fn mark_shadow_window() {
    SHADOW.store(true, Ordering::SeqCst);
}

/// Whether a non-local repository rule executed now may be re-probed instead
/// of tainting the run (crate::repository_store::materialize_lazy): the
/// window is open and may be saved (not a verify shadow). The warm probe
/// then reads the publication back exactly as the next invocation's would —
/// the specification pointer, the manifest's recorded inputs, the REPO tree
/// — so a snapshot saved from this run validates what that invocation's
/// full analysis would reuse.
pub fn reprobes_executions() -> bool {
    active().is_some() && !SHADOW.load(Ordering::Relaxed)
}

/// Whether the window's recorder already holds a taint that keeps the run
/// from being saved, other than `except` and `extension-output` (which a
/// snapshot serving only derived hits ignores) (events still in a frame of some
/// thread are not seen: an optimisation only — it saves a re-probe that
/// could not make the run saveable).
pub fn tainted_otherwise(except: Taint) -> bool {
    wait_commits();
    active().is_some_and(|recorder| {
        lock(&recorder.taints).keys().any(|taint| {
            *taint != except && !taint.plan_dependent() && *taint != Taint::ExtensionOutput
        })
    })
}

/// Forget what the window recorded for `path` (every operation): a store
/// file this process itself just replaced — a repository's specification
/// pointer, re-read by the warm probe after a publication
/// (crate::repository_store) — whose earlier outcome described the state
/// before the replacement. Ordered like every other event: inside a frame
/// it applies at the frame's commit, after the frame's earlier events (an
/// earlier outcome kept in a captured child set that is replayed later
/// still conflicts with the new one: Unstable, never saved).
pub fn supersede(path: &Path) {
    if let Some(recorder) = active() {
        if recorder.redirected() {
            push_event(Event::Supersede(path.to_path_buf()));
        } else {
            recorder.store_supersede(path);
        }
    }
}

/// Whether the recording window is open.
#[inline]
pub fn recording() -> bool {
    if PRIVATE_RECORDING.with(std::cell::Cell::get) {
        return true;
    }
    #[cfg(test)]
    if THREAD_RECORDER.with(std::cell::Cell::get).is_some() {
        return true;
    }
    RECORDING.load(Ordering::Relaxed)
}

pub(crate) fn current_recording() -> Option<Recording> {
    wait_commits();
    active().map(Recorder::snapshot)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- records ---------------------------------------------------------------

/// A file's content identity for stat-based trust: node id, size, mtime and
/// ctime (Bazel's DigestUtils / FileContentsProxy; ctime because `mv` and
/// `touch -d` preserve or restore mtime).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StatKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

impl StatKey {
    pub fn of(metadata: &fs::Metadata) -> Self {
        let ns =
            |seconds: i64, nanos: i64| seconds.saturating_mul(1_000_000_000).saturating_add(nanos);
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime_ns: ns(metadata.mtime(), metadata.mtime_nsec()),
            ctime_ns: ns(metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    /// The file may still change without changing this key: its mtime or
    /// ctime is within [`RACY_MARGIN_NS`] of `reference_ns` or later (a
    /// future-dated timestamp is always racy).
    pub fn racy(&self, reference_ns: i64) -> bool {
        self.mtime_ns
            .max(self.ctime_ns)
            .saturating_add(RACY_MARGIN_NS)
            > reference_ns
    }
}

impl fmt::Display for StatKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}:{}:{}",
            self.dev, self.ino, self.size, self.mtime_ns, self.ctime_ns
        )
    }
}

/// A file type class (no permissions, no timestamps).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl FileKind {
    pub fn of(file_type: fs::FileType) -> Self {
        if file_type.is_symlink() {
            Self::Symlink
        } else if file_type.is_dir() {
            Self::Dir
        } else if file_type.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }

    /// The dump / digest letter: `f`, `d`, `l` or `o`.
    pub fn letter(self) -> u8 {
        match self {
            Self::File => b'f',
            Self::Dir => b'd',
            Self::Symlink => b'l',
            Self::Other => b'o',
        }
    }
}

/// Which entries of a directory listing the caller uses (PLAN-L2 §1b): the
/// record digests exactly those, so e.g. a new `.go` file in a package that
/// is only walked by `//x/...` discovery does not invalidate the snapshot.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Projection {
    /// Every entry (names and types).
    All,
    /// Entries that are directories without following symlinks (package
    /// discovery, `workspace::discover_packages_skipping`).
    Directories,
    /// Entries one glob include pattern can match or descend into at
    /// `relative` (below the package), plus the BUILD markers a subpackage
    /// lookup consults and undecodable names (`glob::listing_keeps`).
    Glob { pattern: String, relative: String },
    /// [`Projection::All`] or [`Projection::Glob`] (`pattern`) without the
    /// regular files a `glob()`'s exclude patterns remove (at `relative`
    /// below the package): they are never results, so a `.pyc` written
    /// beside sources an exclude names changes nothing a glob used.
    Excluding {
        pattern: Option<String>,
        relative: String,
        excludes: Vec<String>,
    },
}

impl Projection {
    /// Whether the projection keeps the entry `name` of `directory`; `kind`
    /// is the entry's unfollowed type when known (an entry whose type cannot
    /// be read is kept so the caller sees the error). A glob's listings
    /// leave out the convenience symlinks (globs never traverse them,
    /// crate::convenience_symlinks::is_convenience_link): a build creating
    /// or retargeting them changes no glob's listing.
    pub fn keeps(&self, directory: &Path, name: &OsStr, kind: Option<FileKind>) -> bool {
        match self {
            Self::All => true,
            Self::Directories => kind.is_none_or(|kind| kind == FileKind::Dir),
            Self::Glob { pattern, relative } => {
                crate::glob::listing_keeps(pattern, relative, name)
                    && !convenience_link(directory, name, kind)
            }
            Self::Excluding {
                pattern, relative, ..
            } => {
                pattern
                    .as_ref()
                    .is_none_or(|pattern| crate::glob::listing_keeps(pattern, relative, name))
                    && !convenience_link(directory, name, kind)
            }
        }
    }

    /// Whether the recorded digest of a listing holds an entry the
    /// projection [`keeps`](Self::keeps): all of them, but the excluded
    /// regular files of [`Projection::Excluding`] — the caller still sees
    /// them (a `glob()`'s `allow_empty` check of each include counts them;
    /// a listing whose digest they would change keeps every result).
    pub fn digests(&self, directory: &Path, name: &OsStr, kind: Option<FileKind>) -> bool {
        self.keeps(directory, name, kind)
            && match self {
                Self::Excluding {
                    relative, excludes, ..
                } => {
                    !(kind == Some(FileKind::File)
                        && crate::glob::excluded_entry(excludes, relative, name))
                }
                _ => true,
            }
    }

    /// Compile this projection once before iterating a directory's entries,
    /// avoiding repeated pattern parsing and double `keeps` checks per entry.
    pub(crate) fn compile(&self) -> CompiledProjection<'_> {
        match self {
            Self::All => CompiledProjection::All,
            Self::Directories => CompiledProjection::Directories,
            Self::Glob { pattern, relative } => CompiledProjection::Glob(
                crate::glob::CompiledListing::new(Some(pattern.as_str()), relative, &[]),
            ),
            Self::Excluding {
                pattern,
                relative,
                excludes,
            } => CompiledProjection::Excluding(crate::glob::CompiledListing::new(
                pattern.as_deref(),
                relative,
                excludes,
            )),
        }
    }
}

pub(crate) enum CompiledProjection<'a> {
    All,
    Directories,
    Glob(crate::glob::CompiledListing<'a>),
    Excluding(crate::glob::CompiledListing<'a>),
}

impl CompiledProjection<'_> {
    /// Returns `(keep, digest)` in a single pass without repeating `keeps`.
    #[inline]
    pub(crate) fn classify(
        &self,
        directory: &Path,
        name: &OsStr,
        kind: Option<FileKind>,
    ) -> (bool, bool) {
        match self {
            Self::All => (true, true),
            Self::Directories => {
                let keep = kind.is_none_or(|kind| kind == FileKind::Dir);
                (keep, keep)
            }
            Self::Glob(listing) => {
                let keep = listing.keeps(name) && !convenience_link(directory, name, kind);
                (keep, keep)
            }
            Self::Excluding(listing) => {
                let keep = listing.keeps(name) && !convenience_link(directory, name, kind);
                let digest = keep && !(kind == Some(FileKind::File) && listing.excluded_file(name));
                (keep, digest)
            }
        }
    }

    #[inline]
    pub(crate) fn digests(&self, directory: &Path, name: &OsStr, kind: Option<FileKind>) -> bool {
        self.classify(directory, name, kind).1
    }
}

/// A symlink entry that is a convenience symlink
/// (crate::convenience_symlinks::is_convenience_link).
fn convenience_link(directory: &Path, name: &OsStr, kind: Option<FileKind>) -> bool {
    kind == Some(FileKind::Symlink)
        && crate::convenience_symlinks::is_convenience_link(directory, name)
}

impl fmt::Display for Projection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Directories => f.write_str("dirs"),
            Self::Glob { pattern, relative } => {
                write!(f, "glob:{}@{}", escape_str(pattern), escape_str(relative))
            }
            Self::Excluding {
                pattern,
                relative,
                excludes,
            } => {
                match pattern {
                    Some(pattern) => write!(f, "glob:{}", escape_str(pattern))?,
                    None => f.write_str("all")?,
                }
                write!(f, "@{}", escape_str(relative))?;
                for exclude in excludes {
                    write!(f, "-{}", escape_str(exclude))?;
                }
                Ok(())
            }
        }
    }
}

/// One kind of filesystem observation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    /// Contents read (or hashed).
    Read,
    /// `metadata` (following symlinks): the type class.
    Stat,
    /// `symlink_metadata`: the type class; a symlink's target.
    Lstat,
    /// A projected directory listing.
    ReadDir(Projection),
    /// `canonicalize`: the resulting path.
    Canon,
    /// `read_link`: the target.
    ReadLink,
    /// Read owned by one repository selection, not an ordinary file consumer.
    /// Only a current proof of this canonical selection can replace its guard.
    SelectionRead(String),
    /// The shared pointer was absent before selecting a workspace pointer.
    SelectionAbsent(String),
    /// The hidden lockfile's entries of these module extensions (sorted):
    /// a READ whose digest is crate::lockfile::Lockfile::entries_digest of
    /// the file parsed (an absent or unreadable file is an empty lockfile),
    /// not of its bytes ([`note_lockfile_entries`]).
    LockfileEntries(Vec<String>),
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Read => "READ",
            Self::Stat => "STAT",
            Self::Lstat => "LSTAT",
            Self::ReadDir(_) => "READDIR",
            Self::Canon => "CANON",
            Self::ReadLink => "READLINK",
            Self::SelectionRead(_) => "SELECTION_READ",
            Self::SelectionAbsent(_) => "SELECTION_ABSENT",
            Self::LockfileEntries(_) => "LOCKFILE_ENTRIES",
        }
    }
}

/// What an observation saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The call failed with this errno (-1 when the error has none).
    Error(i32),
    /// READ: the SHA-256 of the bytes read, the stat key (lstat before the
    /// read, fstat after it; equal or the run is Unstable) and whether the key
    /// was racy at the window start.
    Read {
        sha256: [u8; 32],
        key: StatKey,
        racy: bool,
    },
    /// STAT / LSTAT of a non-symlink: the type class.
    Kind(FileKind),
    /// LSTAT of a symlink: its target.
    Link(PathBuf),
    /// READDIR: the digest of the projected `(name, type)` entries, their
    /// number, the directory's stat key (before and after the listing) and
    /// whether it was racy.
    Listing {
        digest: [u8; 32],
        entries: u32,
        key: StatKey,
        racy: bool,
    },
    /// CANON / READLINK: the resulting path.
    Path(PathBuf),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error(errno) => write!(f, "error:{errno}"),
            Self::Read { sha256, key, racy } => write!(
                f,
                "sha256:{} key:{key}{}",
                hex(sha256),
                if *racy { " racy" } else { "" }
            ),
            Self::Kind(kind) => write!(f, "kind:{}", kind.letter() as char),
            Self::Link(target) => write!(f, "link:{}", escape(target.as_os_str())),
            Self::Listing {
                digest,
                entries,
                key,
                racy,
            } => write!(
                f,
                "entries:{entries} digest:{} key:{key}{}",
                hex(digest),
                if *racy { " racy" } else { "" }
            ),
            Self::Path(path) => write!(f, "path:{}", escape(path.as_os_str())),
        }
    }
}

/// One observation of a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub op: Op,
    pub outcome: Outcome,
}

/// One environment variable read during the window, as a digest: the value
/// of the command's repository environment (the client environment with
/// `--repo_env` applied, crate::repo_env — the only environment the window
/// reads, crate::repository_environment), which a hit validates against the
/// repository environment of its own command line
/// (crate::snapshot::validate::Environment; L2-W5f review F1: an option
/// that sets a name does not fix it — a later `--repo_env=NAME` inherits
/// the client's value again).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvObservation {
    /// SHA-256 of the value's bytes; `None` when unset.
    pub digest: Option<[u8; 32]>,
}

/// One entry of a verified repository tree (INTEGRITY).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrityEntry {
    pub path: PathBuf,
    /// The lstat outcome: `Ok((kind, key))`, or the errno.
    pub state: Result<(FileKind, StatKey), i32>,
    pub racy: bool,
}

/// A repository root the run verified (REPO + its INTEGRITY entries).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryRecord {
    /// `registry`, `direct`, `git` or `builtin`.
    pub kind: &'static str,
    pub name: String,
    pub root: PathBuf,
    pub manifest: Option<PathBuf>,
    pub entries: Vec<IntegrityEntry>,
}

/// Conditions under which a run is never saved (PLAN-L2 §1b "Taints").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Taint {
    /// Network access: registry files, archive, extension or repository
    /// downloads, Git fetches.
    Network,
    /// A repository rule that is not `local = True` was executed (a cold
    /// fetch or a changed specification) and the warm probe run again after
    /// its publication did not reuse it, or it printed
    /// (crate::repository_store's `ExecutedTaint`, [`reprobes_executions`]).
    /// Local rules always execute; they are replayed and compared instead
    /// (crate::snapshot::replay).
    RepositoryRuleExecuted,
    /// A local repository rule printed (print(), `execute(quiet=False)`,
    /// the reproducibility DEBUG lines): v1 of the replay protocol does not
    /// splice live output into the replayed stderr (PLAN-L2 update 1 §(b)).
    LocalRepositoryOutput,
    /// Replaying a local repository rule did not reproduce its recorded
    /// identity inputs and tree (the record mode's dry run).
    ReplayMismatch,
    /// A module extension's implementation was evaluated (not reused from a
    /// lockfile entry).
    ExtensionEvaluated,
    /// A module extension evaluated in this run printed (and its result
    /// otherwise stands as the next run's reuse of its lockfile entry,
    /// crate::repository's extension re-probe): the next run prints
    /// nothing, so a snapshot of this run may only serve derived hits,
    /// which never replay the planning's stderr (`bazel-rs affected`'s
    /// scoped planning, crate::snapshot::save::Save::set_derive_only).
    ExtensionOutput,
    /// A repository tree was (re)published: archive extraction, Git export,
    /// built-in tools staging.
    RepositoryMaterialized,
    /// MODULE.bazel.lock or the hidden lockfile would be written.
    LockfileWritePending,
    /// A symlink hop left its repository into another live (not
    /// content-addressed) repository root — a `local_path_override` module
    /// or a local registry source — whose use depends on what was
    /// materialized earlier in the run. Published store trees, the main
    /// repository and plain host paths resolve the same in any order and
    /// every hop is recorded (crate::source_links::LinkPolicy::hop_taint).
    CrossRepositorySymlink,
    /// An action uses a build-info callback (`transform_version_file` /
    /// `transform_info_file`), which runs Starlark at plan time.
    BuildInfo,
    /// An Args expansion over a tree artifact calls a Starlark `map_each`
    /// at execution time.
    MapEach,
    /// The `--workspace_status_command` wrote to stderr while planning
    /// computed the status: a snapshot hit replays the window's stderr and
    /// computes the status again (L2-W5), so it would print twice.
    WorkspaceStatusStderr,
    /// Planning failed, reported errors, or the command failed.
    Errors,
    /// An observation changed during the window.
    Unstable,
    /// A test or debug hook is set (BAZEL_RS_LOADING_JITTER,
    /// BAZEL_RS_LOADING_NO_DEMAND, BAZEL_RS_DEBUG_*).
    TestHook,
}

impl Taint {
    pub fn name(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::RepositoryRuleExecuted => "repository-rule-executed",
            Self::LocalRepositoryOutput => "local-repository-output",
            Self::ReplayMismatch => "local-repository-replay-mismatch",
            Self::ExtensionEvaluated => "extension-evaluated",
            Self::ExtensionOutput => "extension-output",
            Self::RepositoryMaterialized => "repository-materialized",
            Self::LockfileWritePending => "lockfile-write-pending",
            Self::CrossRepositorySymlink => "cross-repository-symlink",
            Self::BuildInfo => "build-info-callback",
            Self::MapEach => "map-each-deferred",
            Self::WorkspaceStatusStderr => "workspace-status-stderr",
            Self::Errors => "errors",
            Self::Unstable => "unstable",
            Self::TestHook => "test-hook",
        }
    }

    /// Recorded when an action is registered during analysis, which the
    /// plan may still prune (it keeps only the actions requested outputs
    /// need): an upper bound until the planned request itself is checked
    /// ([`settle_plan_taints`], L2-W4), which keeps only the plan's own.
    pub fn plan_dependent(self) -> bool {
        matches!(self, Self::BuildInfo | Self::MapEach)
    }
}

/// How often a taint occurred, with the first details (deduplicated).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaintRecord {
    pub count: usize,
    pub details: Vec<String>,
}

// ---- the recorder ----------------------------------------------------------

type Shard = Mutex<crate::fast_hash::FxHashMap<PathBuf, Vec<Observation>>>;

/// Who recorded a repository root (see [`repository_tree`],
/// [`crossed_tree`], [`local_tree`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    /// The repository that owns the tree verified it (a reused
    /// publication): its REPO record is final.
    Owner,
    /// A link crossed into a published tree no root of the invocation
    /// named yet: its REPO record stands until an owner claims the tree.
    Crossing,
    /// A local repository rule published the tree: replayed, never a REPO.
    Local,
}

/// The REPO records of a window, one per root (in no order: a recording
/// sorts them), indexed by root: thousands of trees are claimed, each
/// claim looks its root up.
#[derive(Default)]
struct Repositories {
    list: Vec<RepositoryRecord>,
    index: crate::fast_hash::FxHashMap<PathBuf, usize>,
}

impl Repositories {
    fn get_mut(&mut self, root: &Path) -> Option<&mut RepositoryRecord> {
        let position = *self.index.get(root)?;
        self.list.get_mut(position)
    }

    /// Forget `root`'s record, if any.
    fn remove(&mut self, root: &Path) {
        let Some(position) = self.index.remove(root) else {
            return;
        };
        self.list.swap_remove(position);
        if let Some(moved) = self.list.get(position) {
            self.index.insert(moved.root.clone(), position);
        }
    }

    /// Add `record` (its root has none: [`Self::remove`] first).
    fn push(&mut self, record: RepositoryRecord) {
        self.remove(&record.root);
        self.index.insert(record.root.clone(), self.list.len());
        self.list.push(record);
    }

    fn take(&mut self) -> Vec<RepositoryRecord> {
        self.index = Default::default();
        std::mem::take(&mut self.list)
    }
}

/// The process-global recorder of one window.
pub struct Recorder {
    window_start_ns: i64,
    started: Instant,
    /// Observations made inside an open frame of the observing thread go
    /// to the frame (the window's recorder; see the module docs).
    framed: bool,
    /// The process-global window recorder ([`open_window`]); private proof
    /// recordings and thread-local test recorders leave this false so
    /// [`keep_per_tree_entries`] does not alter them.
    global: bool,
    shards: Vec<Shard>,
    env: Mutex<BTreeMap<OsString, EnvObservation>>,
    repositories: Mutex<Repositories>,
    selections: Mutex<BTreeMap<String, crate::repository_publication::Receipt>>,
    /// The specification pointers this process replaced, with the
    /// repository whose selection they name ([`supersede_selection`]): an
    /// absence of one observed before the replacement but reaching the
    /// recorder after it (a probe's captured set replayed later) is
    /// dropped too.
    superseded_selections: Mutex<BTreeSet<(PathBuf, String)>>,
    repository_roots: Mutex<HashMap<PathBuf, Claim>>,
    taints: Mutex<BTreeMap<Taint, TaintRecord>>,
    /// Provisional [`Taint::ExtensionEvaluated`] taints ([`provisional_taint`]):
    /// part of every view of the taints until confirmed
    /// ([`confirm_provisional`]).
    provisional: Mutex<BTreeSet<String>>,
    /// Provisional [`Taint::Network`] taints by their confirmation key
    /// ([`HeldTaint::provisional`]): the network details of a registry
    /// file transfer that the lockfile this command writes may settle;
    /// part of every view of the taints until confirmed
    /// ([`confirm_network`]).
    provisional_network: Mutex<BTreeMap<String, Vec<String>>>,
    /// The plan-dependent taints analysis registered, once the planned
    /// request decided them ([`settle_plan_taints`]).
    plan_registered: Mutex<Option<BTreeMap<Taint, TaintRecord>>>,
    window: Mutex<Option<Duration>>,
    /// The trees claims inside frames walked, by root ([`Self::walked`]):
    /// a store tree does not change once published, so the evaluator's
    /// attempts that obtain one root concurrently (each claiming it in its
    /// frame before any reached the recorder) walk it once.
    walks: Mutex<HashMap<PathBuf, Arc<RepositoryRecord>>>,
    /// The roots being walked for [`Self::walked`] now (snapshot-miss2: a
    /// claim of one waits for that walk instead of walking it too; dozens
    /// of probes claim the same large tree at once).
    walking: Mutex<HashMap<PathBuf, Arc<WalkDone>>>,
}

/// A walk in progress ([`Recorder::walked`]): done, and its waiters.
type WalkDone = (Mutex<bool>, std::sync::Condvar);

/// Everything one window recorded, sorted (paths in byte order).
#[derive(Clone, Debug, Default)]
pub struct Recording {
    pub window_start_ns: i64,
    /// Window length; `None` while still open.
    pub window: Option<Duration>,
    pub observations: Vec<(PathBuf, Observation)>,
    pub env: Vec<(OsString, EnvObservation)>,
    pub repositories: Vec<RepositoryRecord>,
    /// Advisory non-local selection receipts. Raw pointer dependencies remain
    /// mandatory until the guarded historical-adoption protocol is enabled.
    pub selections: Vec<crate::repository_publication::Receipt>,
    /// The roots of `repositories` only a link crossing recorded: no
    /// repository of the run claimed them (sorted).
    pub crossed: Vec<PathBuf>,
    pub taints: BTreeMap<Taint, TaintRecord>,
    /// What analysis registered of the plan-dependent taints, once the
    /// planned request decided them ([`settle_plan_taints`]: `taints` then
    /// holds only the plan's own); `None` while undecided.
    pub plan_registered: Option<BTreeMap<Taint, TaintRecord>>,
}

impl Recording {
    /// Number of distinct observed paths.
    pub fn distinct_paths(&self) -> usize {
        let mut count = 0;
        let mut previous: Option<&Path> = None;
        for (path, _) in &self.observations {
            if previous != Some(path.as_path()) {
                count += 1;
                previous = Some(path);
            }
        }
        count
    }
}

fn now_ns() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn errno(error: &io::Error) -> i32 {
    error.raw_os_error().unwrap_or(-1)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn shard_of(path: &Path) -> usize {
    // (Path's hash agrees with its equality: one shard per path whatever
    // its spelling.)
    let mut hasher = crate::fast_hash::FxHasher::default();
    path.hash(&mut hasher);
    crate::fast_hash::shard_of(hasher.finish(), SHARDS)
}

/// The digest of a projected listing: `(name, type letter)` pairs in byte
/// order, each NUL-framed. Shared by recording and validation.
pub fn listing_digest(entries: &mut [(OsString, u8)]) -> [u8; 32] {
    entries.sort();
    let mut digest = Sha256::new();
    for (name, kind) in entries.iter() {
        digest.update(name.as_bytes());
        digest.update([0, *kind, 0]);
    }
    digest.finalize().into()
}

impl Recorder {
    fn new(window_start_ns: i64) -> Self {
        Self {
            window_start_ns,
            started: Instant::now(),
            framed: false,
            global: false,
            shards: (0..SHARDS).map(|_| Mutex::default()).collect(),
            env: Mutex::default(),
            repositories: Mutex::default(),
            selections: Mutex::default(),
            superseded_selections: Mutex::default(),
            repository_roots: Mutex::default(),
            taints: Mutex::default(),
            provisional: Mutex::default(),
            provisional_network: Mutex::default(),
            plan_registered: Mutex::default(),
            window: Mutex::default(),
            walks: Mutex::default(),
            walking: Mutex::default(),
        }
    }

    /// A recorder whose observations go to the observing thread's open
    /// frame, if any (the window's; see the module docs).
    fn framed(window_start_ns: i64) -> Self {
        Self {
            framed: true,
            ..Self::new(window_start_ns)
        }
    }

    /// Whether an event observed now goes to a frame of this thread
    /// instead of the recorder ([`Self::observe`] and its siblings). A
    /// loading worker (no-demand mode) only ever records inside its load
    /// unit's frame (crate::package::evaluate_load_unit) or a capture in
    /// it; so does the coordinator under no-demand (a discarded hint, the
    /// `BAZEL_RS_LOADING_NO_DEMAND` test hook's units).
    fn redirected(&self) -> bool {
        if !self.framed {
            return false;
        }
        let framed = in_frame();
        debug_assert!(
            framed || !crate::repository_demand::no_demand_active() || !hook(Hook::Unit),
            "a no-demand thread recorded outside a frame"
        );
        framed
    }

    fn observe(&self, path: &Path, op: Op, outcome: Outcome) {
        if self.redirected() {
            push_event(Event::Observe(path.to_path_buf(), op, outcome));
            return;
        }
        self.store_observation(path, op, outcome);
    }

    /// [`Self::observe`] into the recorder itself.
    ///
    /// `Path` equality ignores a trailing separator (`root.join("")` of an
    /// empty package spells `root/`), so two spellings of one path share
    /// an entry: it keeps the byte-wise smallest spelling seen, whatever
    /// order the observations come in (W6R: workers' units reach the
    /// recorder in another order than one loading thread's loads).
    fn store_observation(&self, path: &Path, op: Op, outcome: Outcome) {
        self.store_observation_ref(path, &op, &outcome);
    }

    /// [`Self::store_observation`] by reference: a repeated observation
    /// (most of a replayed set's) is compared, never copied.
    fn store_observation_ref(&self, path: &Path, op: &Op, outcome: &Outcome) {
        // A pointer's absence before it was published — by this process
        // ([`Self::store_supersede_selection`]) or by another one whose
        // publication this process then read and reused (the double-checked
        // probe under the writer lock, a concurrent `affected` planning) —
        // is superseded by that publication, in whatever order the events
        // arrive: what the analysis used is the publication it read.
        match op {
            Op::SelectionAbsent(canonical)
                if lock(&self.superseded_selections)
                    .contains(&(path.to_path_buf(), canonical.clone())) =>
            {
                return;
            }
            Op::SelectionRead(canonical) => {
                self.store_supersede_selection_absence(path, canonical);
            }
            _ => {}
        }
        let mut shard = lock(&self.shards[shard_of(path)]);
        if let Some((spelled, _)) = shard.get_key_value(path)
            && path.as_os_str().as_bytes() < spelled.as_os_str().as_bytes()
            && let Some((_, observations)) = shard.remove_entry(path)
        {
            shard.insert(path.to_path_buf(), observations);
        }
        let conflict = match shard.get_mut(path) {
            Some(observations) => match observations.iter().find(|seen| seen.op == *op) {
                Some(seen) if seen.outcome == *outcome => None,
                Some(seen) => Some(format!(
                    "{} {}: {} then {outcome}",
                    op.name(),
                    escape(path.as_os_str()),
                    seen.outcome
                )),
                None => {
                    observations.push(Observation {
                        op: op.clone(),
                        outcome: outcome.clone(),
                    });
                    None
                }
            },
            None => {
                shard.insert(
                    path.to_path_buf(),
                    vec![Observation {
                        op: op.clone(),
                        outcome: outcome.clone(),
                    }],
                );
                None
            }
        };
        drop(shard);
        if let Some(conflict) = conflict {
            self.store_taint(Taint::Unstable, conflict);
        }
    }

    /// The outcome recorded so far for `op` of `path` (frames not yet
    /// committed aside): incremental analysis checks that what changed
    /// was observed again (crate::snapshot::incremental).
    pub fn observed(&self, path: &Path, op: &Op) -> Option<Outcome> {
        wait_commits();
        lock(&self.shards[shard_of(path)])
            .get(path)?
            .iter()
            .find(|seen| seen.op == *op)
            .map(|seen| seen.outcome.clone())
    }

    /// [`supersede`] in the recorder itself.
    fn store_supersede(&self, path: &Path) {
        lock(&self.shards[shard_of(path)]).remove(path);
    }

    /// A read of the pointer at `path` for `canonical`: its absences
    /// recorded before or after are superseded ([`Self::store_observation`]).
    fn store_supersede_selection_absence(&self, path: &Path, canonical: &str) {
        lock(&self.superseded_selections).insert((path.to_path_buf(), canonical.to_owned()));
        if let Some(observations) = lock(&self.shards[shard_of(path)]).get_mut(path) {
            observations.retain(|observation| {
                !matches!(&observation.op, Op::SelectionAbsent(owner) if owner == canonical)
            });
        }
    }

    fn store_supersede_selection(&self, path: &Path, canonical: &str) {
        lock(&self.superseded_selections).insert((path.to_path_buf(), canonical.to_owned()));
        if let Some(observations) = lock(&self.shards[shard_of(path)]).get_mut(path) {
            observations.retain(|observation| {
                !matches!(&observation.op,
                Op::SelectionRead(owner) | Op::SelectionAbsent(owner) if owner == canonical)
            });
        }
    }

    fn taint(&self, kind: Taint, detail: String) {
        if self.redirected() {
            push_event(Event::Taint(kind, detail));
            return;
        }
        self.store_taint(kind, detail);
    }

    /// [`provisional_taint`] (through a frame like any taint).
    fn provisional(&self, detail: String) {
        if self.redirected() {
            push_event(Event::Provisional(detail));
            return;
        }
        lock(&self.provisional).insert(detail);
    }

    /// [`HeldTaint::provisional`] (through a frame like any taint).
    fn provisional_network(&self, key: String, details: Vec<String>) {
        if self.redirected() {
            push_event(Event::ProvisionalNetwork(key, details));
            return;
        }
        lock(&self.provisional_network)
            .entry(key)
            .or_default()
            .extend(details);
    }

    /// The taints with the unconfirmed provisional ones
    /// ([`Taint::ExtensionEvaluated`] and [`Taint::Network`],
    /// `<detail> (unconfirmed)`).
    fn taints_with_provisional(&self) -> BTreeMap<Taint, TaintRecord> {
        let mut taints = lock(&self.taints).clone();
        for details in lock(&self.provisional_network).values() {
            let record = taints.entry(Taint::Network).or_default();
            for detail in details {
                record.count += 1;
                let detail = format!("{detail} (unconfirmed)");
                if record.details.len() < TAINT_DETAILS && !record.details.contains(&detail) {
                    record.details.push(detail);
                }
            }
        }
        let provisional = lock(&self.provisional);
        if !provisional.is_empty() {
            let record = taints.entry(Taint::ExtensionEvaluated).or_default();
            for detail in provisional.iter() {
                record.count += 1;
                let detail = format!("{detail} (unconfirmed)");
                if record.details.len() < TAINT_DETAILS && !record.details.contains(&detail) {
                    record.details.push(detail);
                }
            }
        }
        taints
    }

    /// [`Self::taint`] into the recorder itself.
    fn store_taint(&self, kind: Taint, detail: String) {
        let mut taints = lock(&self.taints);
        let record = taints.entry(kind).or_default();
        record.count += 1;
        if record.details.len() < TAINT_DETAILS && !record.details.contains(&detail) {
            record.details.push(detail);
        }
    }

    fn racy(&self, key: &StatKey) -> bool {
        key.racy(self.window_start_ns)
    }

    /// See [`settle_plan_taints`].
    fn settle_plan(&self, blockers: impl IntoIterator<Item = (Taint, String)>) {
        let mut taints = lock(&self.taints);
        let kinds: Vec<Taint> = taints
            .keys()
            .copied()
            .filter(|kind| kind.plan_dependent())
            .collect();
        let mut registered = lock(&self.plan_registered);
        let registered = registered.get_or_insert_with(BTreeMap::new);
        for kind in kinds {
            if let Some(record) = taints.remove(&kind) {
                let into = registered.entry(kind).or_default();
                into.count += record.count;
                for detail in record.details {
                    if into.details.len() < TAINT_DETAILS && !into.details.contains(&detail) {
                        into.details.push(detail);
                    }
                }
            }
        }
        drop(taints);
        for (kind, detail) in blockers {
            self.store_taint(kind, detail);
        }
    }

    fn observe_lstat(&self, path: &Path, result: &io::Result<fs::Metadata>) {
        let outcome = match result {
            Ok(metadata) if metadata.file_type().is_symlink() => match fs::read_link(path) {
                Ok(target) => Outcome::Link(target),
                Err(error) => {
                    self.taint(
                        Taint::Unstable,
                        format!("LSTAT {}: link vanished: {error}", escape(path.as_os_str())),
                    );
                    Outcome::Error(errno(&error))
                }
            },
            Ok(metadata) => Outcome::Kind(FileKind::of(metadata.file_type())),
            Err(error) => Outcome::Error(errno(error)),
        };
        self.observe(path, Op::Lstat, outcome);
    }

    /// The stat key a READ of `path` trusts, taken before the read: lstat, or
    /// for a symlink the target's stat (the link itself becomes an LSTAT
    /// observation, so retargeting it is seen).
    fn key_before(&self, path: &Path) -> Option<StatKey> {
        let lstat = fs::symlink_metadata(path);
        match &lstat {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                self.observe_lstat(path, &lstat);
                fs::metadata(path)
                    .ok()
                    .map(|metadata| StatKey::of(&metadata))
            }
            Ok(metadata) => Some(StatKey::of(metadata)),
            Err(_) => None,
        }
    }

    fn finish_read(
        &self,
        path: &Path,
        before: Option<StatKey>,
        after: io::Result<fs::Metadata>,
        sha256: [u8; 32],
    ) {
        let after = after.ok().map(|metadata| StatKey::of(&metadata));
        let key = match (before, after) {
            (Some(before), Some(after)) if before == after => after,
            (_, after) => {
                self.taint(
                    Taint::Unstable,
                    format!("READ {}: changed while read", escape(path.as_os_str())),
                );
                after.or(before).unwrap_or_default()
            }
        };
        let racy = self.racy(&key);
        self.observe(path, Op::Read, Outcome::Read { sha256, key, racy });
    }

    /// [`note_read_digest`]: READ with the key `opened` (the stat the
    /// digest memo's lookup used), and — as in [`Recorder::key_before`] —
    /// the LSTAT of a symlink at `path`.
    fn read_digest(&self, path: &Path, opened: &fs::Metadata, sha256: [u8; 32]) {
        let lstat = fs::symlink_metadata(path);
        if lstat
            .as_ref()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            self.observe_lstat(path, &lstat);
        }
        let key = StatKey::of(opened);
        let racy = self.racy(&key);
        self.observe(path, Op::Read, Outcome::Read { sha256, key, racy });
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.read_staged(path).map_err(ReadError::into_inner)
    }

    fn read_staged(&self, path: &Path) -> Result<Vec<u8>, ReadError> {
        let before = self.key_before(path);
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) => {
                self.observe(path, Op::Read, Outcome::Error(errno(&error)));
                return Err(ReadError::Open(error));
            }
        };
        // fs::read's size hint (it ignores a failing fstat too).
        let size = file
            .metadata()
            .ok()
            .and_then(|metadata| usize::try_from(metadata.len()).ok());
        let mut bytes = Vec::with_capacity(size.unwrap_or(0));
        if let Err(error) = file.read_to_end(&mut bytes) {
            self.observe(path, Op::Read, Outcome::Error(errno(&error)));
            return Err(ReadError::Read(error));
        }
        self.finish_read(path, before, file.metadata(), sha256(&bytes));
        Ok(bytes)
    }

    fn sha256_file(&self, path: &Path) -> io::Result<[u8; 32]> {
        let before = self.key_before(path);
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) => {
                self.observe(path, Op::Read, Outcome::Error(errno(&error)));
                return Err(error);
            }
        };
        let mut digest = Sha256::new();
        if let Err(error) = io::copy(&mut file, &mut digest) {
            self.observe(path, Op::Read, Outcome::Error(errno(&error)));
            return Err(error);
        }
        let sha256 = digest.finalize().into();
        self.finish_read(path, before, file.metadata(), sha256);
        Ok(sha256)
    }

    fn read_dir_projected(
        &self,
        directory: &Path,
        projection: &Projection,
    ) -> io::Result<Vec<io::Result<DirEntry>>> {
        let op = Op::ReadDir(projection.clone());
        let before = fs::metadata(directory)
            .ok()
            .map(|metadata| StatKey::of(&metadata));
        let entries = match open_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                self.observe(directory, op, Outcome::Error(errno(&error)));
                return Err(error);
            }
        };
        let compiled = projection.compile();
        let mut kept = Vec::new();
        let mut digested = Vec::new();
        let mut failure = None;
        for entry in entries {
            match entry {
                Ok(entry) => {
                    let entry = DirEntry::of(&entry);
                    let name = entry.file_name();
                    let kind = entry.file_type().ok().map(FileKind::of);
                    let (keep, digest) = compiled.classify(directory, &name, kind);
                    if keep {
                        if digest {
                            digested.push((name, kind.map_or(b'e', FileKind::letter)));
                        }
                        kept.push(Ok(entry));
                    }
                }
                Err(error) => {
                    failure.get_or_insert(errno(&error));
                    kept.push(Err(error));
                }
            }
        }
        let after = fs::metadata(directory)
            .ok()
            .map(|metadata| StatKey::of(&metadata));
        let outcome = match failure {
            Some(errno) => Outcome::Error(errno),
            None => {
                let key = match (before, after) {
                    (Some(before), Some(after)) if before == after => after,
                    (_, after) => {
                        self.taint(
                            Taint::Unstable,
                            format!(
                                "READDIR {}: changed while listed",
                                escape(directory.as_os_str())
                            ),
                        );
                        after.or(before).unwrap_or_default()
                    }
                };
                Outcome::Listing {
                    entries: u32::try_from(digested.len()).unwrap_or(u32::MAX),
                    digest: listing_digest(&mut digested),
                    key,
                    racy: self.racy(&key),
                }
            }
        };
        self.observe(directory, op, outcome);
        Ok(kept)
    }

    fn observe_env(&self, name: &OsStr, value: Option<&OsStr>) {
        self.observe_env_digest(name, value.map(|value| sha256(value.as_bytes())));
    }

    /// [`Self::observe_env`] of a value already digested.
    fn observe_env_digest(&self, name: &OsStr, digest: Option<[u8; 32]>) {
        let observation = EnvObservation { digest };
        if self.redirected() {
            push_event(Event::Env(name.to_owned(), observation));
            return;
        }
        self.store_env(name, observation);
    }

    /// [`Self::observe_env_digest`] into the recorder itself.
    fn store_env(&self, name: &OsStr, observation: EnvObservation) {
        let mut env = lock(&self.env);
        match env.get(name) {
            Some(seen) if *seen == observation => {}
            Some(_) => {
                drop(env);
                self.store_taint(
                    Taint::Unstable,
                    format!("ENV {}: two values in one run", escape(name)),
                );
            }
            None => {
                env.insert(name.to_owned(), observation);
            }
        }
    }

    /// Everything recorded so far, sorted.
    pub fn snapshot(&self) -> Recording {
        wait_commits();
        let mut observations = Vec::new();
        for shard in &self.shards {
            for (path, list) in lock(shard).iter() {
                for observation in list {
                    observations.push((path.clone(), observation.clone()));
                }
            }
        }
        observations.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.op.cmp(&y.op)));
        let mut repositories = lock(&self.repositories).list.clone();
        repositories.sort_by(|a, b| a.root.cmp(&b.root));
        self.restat_manifests(&mut repositories);
        let mut crossed: Vec<PathBuf> = lock(&self.repository_roots)
            .iter()
            .filter(|(_, claim)| **claim == Claim::Crossing)
            .map(|(root, _)| root.clone())
            .collect();
        crossed.sort();
        Recording {
            window_start_ns: self.window_start_ns,
            window: *lock(&self.window),
            observations,
            env: lock(&self.env)
                .iter()
                .map(|(name, observation)| (name.clone(), observation.clone()))
                .collect(),
            repositories,
            selections: lock(&self.selections).values().cloned().collect(),
            crossed,
            taints: self.taints_with_provisional(),
            plan_registered: lock(&self.plan_registered).clone(),
        }
    }

    /// The taints recorded so far, with the unconfirmed provisional ones
    /// ([`provisional_taint`]).
    pub fn taints(&self) -> BTreeMap<Taint, TaintRecord> {
        wait_commits();
        self.taints_with_provisional()
    }

    /// Everything recorded so far, sorted, moved out of the recorder (no
    /// copy of the paths: the analysis snapshot's save after the window
    /// closed, crate::snapshot::save; later calls see only what was recorded
    /// afterwards).
    pub fn take(&self) -> Recording {
        wait_commits();
        // Each path once (the shards' keys), sorted by the paths' bytes
        // (`Path::cmp` parses components; consumers need a deterministic
        // order with a path's observations together), its observations in
        // recorded order sorted by operation (stably): what a stable sort of
        // every observation by (path bytes, operation) gives, without that
        // sort's scratch copy of half of them (~/code: 0.5 M observations,
        // beside the plan's encoding).
        let shards: Vec<_> = self
            .shards
            .iter()
            .map(|shard| std::mem::take(&mut *lock(shard)))
            .collect();
        let mut paths: Vec<(PathBuf, Vec<Observation>)> =
            Vec::with_capacity(shards.iter().map(|entries| entries.len()).sum());
        for entries in shards {
            paths.extend(entries);
        }
        paths.sort_unstable_by(|(a, _), (b, _)| {
            a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
        });
        let total = paths.iter().map(|(_, list)| list.len()).sum();
        let mut observations = Vec::with_capacity(total);
        for (path, mut list) in paths {
            list.sort_by(|x, y| x.op.cmp(&y.op));
            // The last observation of the path takes it.
            let last = list.pop();
            for observation in list {
                observations.push((path.clone(), observation));
            }
            if let Some(observation) = last {
                observations.push((path, observation));
            }
        }
        let mut repositories = lock(&self.repositories).take();
        repositories.sort_by(|a, b| a.root.cmp(&b.root));
        self.restat_manifests(&mut repositories);
        let mut crossed: Vec<PathBuf> = lock(&self.repository_roots)
            .iter()
            .filter(|(_, claim)| **claim == Claim::Crossing)
            .map(|(root, _)| root.clone())
            .collect();
        crossed.sort();
        Recording {
            window_start_ns: self.window_start_ns,
            window: *lock(&self.window),
            observations,
            env: lock(&self.env)
                .iter()
                .map(|(name, observation)| (name.clone(), observation.clone()))
                .collect(),
            repositories,
            selections: std::mem::take(&mut *lock(&self.selections))
                .into_values()
                .collect(),
            crossed,
            taints: self.taints_with_provisional(),
            plan_registered: lock(&self.plan_registered).clone(),
        }
    }

    /// The REPO + INTEGRITY record of `root`: the lstat key of every entry
    /// below it (and of the manifest), walked now.
    fn walk_tree(
        &self,
        kind: &'static str,
        name: &str,
        root: &Path,
        manifest: Option<&Path>,
    ) -> RepositoryRecord {
        let start = self.window_start_ns;
        let entry = |path: PathBuf, state: &io::Result<fs::Metadata>| {
            let state = match state {
                Ok(metadata) => Ok((FileKind::of(metadata.file_type()), StatKey::of(metadata))),
                Err(error) => Err(errno(error)),
            };
            let racy = matches!(&state, Ok((_, key)) if key.racy(start));
            IntegrityEntry { path, state, racy }
        };
        let mut entries = Vec::new();
        if let Some(manifest) = manifest {
            entries.push(entry(
                manifest.to_path_buf(),
                &fs::symlink_metadata(manifest),
            ));
        }
        let per_tree = self.global && PER_TREE_ENTRIES.load(Ordering::Relaxed);
        let manifest_inside = manifest.is_some_and(|manifest| manifest.starts_with(root));
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let state = fs::symlink_metadata(&path);
            let directory = state.as_ref().is_ok_and(|metadata| metadata.is_dir());
            entries.push(entry(path.clone(), &state));
            if !directory {
                continue;
            }
            match fs::read_dir(&path) {
                Ok(children) => {
                    for child in children {
                        match child {
                            Ok(child) => {
                                // Under per-tree policy, regular files are discarded below
                                // anyway; skip them from readdir's d_type to avoid lstat and
                                // PathBuf allocation for every file in a verified tree.
                                if per_tree
                                    && !manifest_inside
                                    && child.file_type().is_ok_and(|ft| ft.is_file())
                                {
                                    continue;
                                }
                                pending.push(child.path());
                            }
                            Err(error) => self.taint(
                                Taint::Unstable,
                                format!("INTEGRITY {}: {error}", escape(path.as_os_str())),
                            ),
                        }
                    }
                }
                Err(error) => self.taint(
                    Taint::Unstable,
                    format!("INTEGRITY {}: {error}", escape(path.as_os_str())),
                ),
            }
        }
        if per_tree {
            entries.retain(|entry| {
                entry.path == root
                    || manifest.is_some_and(|manifest| entry.path == manifest)
                    || matches!(entry.state, Ok((FileKind::Dir | FileKind::Symlink, _)))
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        RepositoryRecord {
            kind,
            name: name.to_owned(),
            root: root.to_path_buf(),
            manifest: manifest.map(Path::to_path_buf),
            entries,
        }
    }

    /// Record `root` for `claim` (see [`Claim`]): an owner's record
    /// replaces a crossing's (walked again: the owner may have refreshed
    /// the manifest), so the recording does not depend on whether the link
    /// or the repository came first; a local claim drops a crossing's. The
    /// walk runs unlocked; a claim superseded meanwhile records nothing.
    ///
    /// The manifest's entry always holds its latest key: two verifications
    /// of one publication may race (workers' warm probes,
    /// crate::repository_demand::get_or_probe), and the later one's
    /// fingerprint refresh rewrites the manifest after the first claim
    /// walked it — the manifest is stat'ed again when the record is stored
    /// and on every later owner claim (each verification claims after its
    /// refresh), so a hit never compares against a key the window replaced.
    ///
    /// Inside a frame the claim is an event: the tree is walked here, on
    /// the observing thread (unless the recorder already has the tree's
    /// owner, whose record a later claim only restats), and the claim is
    /// decided when the event reaches the recorder ([`Self::apply_claim`]).
    fn claim_tree(
        &self,
        claim: Claim,
        kind: &'static str,
        name: &str,
        root: &Path,
        manifest: Option<&Path>,
    ) {
        if self.redirected() {
            let owned = lock(&self.repository_roots).get(root) == Some(&Claim::Owner);
            let record =
                (claim != Claim::Local && !owned).then(|| self.walked(kind, name, root, manifest));
            push_event(Event::Claim(ClaimEvent {
                claim,
                kind,
                name: name.to_owned(),
                root: root.to_path_buf(),
                manifest: manifest.map(Path::to_path_buf),
                record,
            }));
            return;
        }
        self.store_claim(claim, kind, name, root, manifest);
    }

    /// [`Self::walk_tree`] of a claim inside a frame, once per tree: an
    /// earlier walk of the same root (and manifest, kind and name) that
    /// found it a directory is reused (its manifest entry is stat'ed again
    /// where the record is stored).
    fn walked(
        &self,
        kind: &'static str,
        name: &str,
        root: &Path,
        manifest: Option<&Path>,
    ) -> Arc<RepositoryRecord> {
        let known = || {
            lock(&self.walks)
                .get(root)
                .filter(|record| {
                    record.kind == kind
                        && record.name == name
                        && record.manifest.as_deref() == manifest
                })
                .cloned()
        };
        if let Some(record) = known() {
            return record;
        }
        // Another thread walking the root: its walk, once it is done (a
        // walk of another kind, name or manifest, or of no directory,
        // leaves this one to walk on its own).
        let walking = {
            let mut walking = lock(&self.walking);
            match walking.get(root) {
                Some(slot) => Some(Arc::clone(slot)),
                None => {
                    walking.insert(root.to_path_buf(), Arc::default());
                    None
                }
            }
        };
        if let Some(slot) = walking {
            let (done, woken) = &*slot;
            let mut done = lock(done);
            while !*done {
                done = woken.wait(done).unwrap_or_else(|e| e.into_inner());
            }
            drop(done);
            if let Some(record) = known() {
                return record;
            }
            return Arc::new(self.walk_tree(kind, name, root, manifest));
        }
        // (Released, waking the waiters, also when the walk panics.)
        struct Release<'r>(&'r Recorder, &'r Path);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                if let Some(slot) = lock(&self.0.walking).remove(self.1) {
                    *lock(&slot.0) = true;
                    slot.1.notify_all();
                }
            }
        }
        let _release = Release(self, root);
        let record = Arc::new(self.walk_tree(kind, name, root, manifest));
        let directory = record
            .entries
            .iter()
            .any(|entry| entry.path == root && matches!(entry.state, Ok((FileKind::Dir, _))));
        if directory {
            lock(&self.walks).insert(root.to_path_buf(), Arc::clone(&record));
        }
        record
    }

    /// [`Self::claim_tree`] into the recorder itself.
    fn store_claim(
        &self,
        claim: Claim,
        kind: &'static str,
        name: &str,
        root: &Path,
        manifest: Option<&Path>,
    ) {
        {
            let mut roots = lock(&self.repository_roots);
            match (roots.get(root), claim) {
                (None, _) | (Some(Claim::Crossing), Claim::Owner | Claim::Local) => {}
                (Some(Claim::Owner), Claim::Owner) => {
                    let mut repositories = lock(&self.repositories);
                    if let Some(record) = repositories.get_mut(root) {
                        restat_manifest(record, self.window_start_ns);
                    }
                    return;
                }
                (Some(_), _) => return,
            }
            roots.insert(root.to_path_buf(), claim);
        }
        let record = (claim != Claim::Local).then(|| self.walk_tree(kind, name, root, manifest));
        let roots = lock(&self.repository_roots);
        if roots.get(root) != Some(&claim) {
            return;
        }
        let mut repositories = lock(&self.repositories);
        repositories.remove(root);
        if let Some(mut record) = record {
            restat_manifest(&mut record, self.window_start_ns);
            repositories.push(record);
            // Owned now: a claim inside a frame walks nothing more.
            lock(&self.walks).remove(root);
        }
    }

    /// Forget the trees claims inside frames walked (memory: the end of
    /// the evaluator's phase 1; a later claim walks again).
    pub fn forget_walks(&self) {
        *lock(&self.walks) = HashMap::new();
    }

    /// A claim event reaching the recorder: [`Self::store_claim`] with the
    /// record walked when the claim was made.
    fn apply_claim(&self, event: ClaimEvent) {
        let ClaimEvent {
            claim,
            kind,
            name,
            root,
            manifest,
            record,
        } = event;
        if record.is_none() && claim != Claim::Local {
            // Walked by nobody: the recorder had the owner when the claim
            // was made (an owner's claim is never replaced, so this is the
            // owner-again case), or unexpectedly not — then walk now.
            self.store_claim(claim, kind, &name, &root, manifest.as_deref());
            return;
        }
        let mut roots = lock(&self.repository_roots);
        match (roots.get(&root), claim) {
            (None, _) | (Some(Claim::Crossing), Claim::Owner | Claim::Local) => {}
            (Some(Claim::Owner), Claim::Owner) => {
                let mut repositories = lock(&self.repositories);
                if let Some(record) = repositories.get_mut(&root) {
                    restat_manifest(record, self.window_start_ns);
                }
                return;
            }
            (Some(_), _) => return,
        }
        roots.insert(root.clone(), claim);
        let mut repositories = lock(&self.repositories);
        repositories.remove(&root);
        if let Some(record) = record {
            // Stored: a later claim inside a frame sees the owner and walks
            // nothing (the walk's copy is not kept twice).
            lock(&self.walks).remove(&root);
            let mut record = Arc::unwrap_or_clone(record);
            restat_manifest(&mut record, self.window_start_ns);
            repositories.push(record);
        }
    }

    /// One event of a frame or a captured set reaching the recorder.
    fn apply_event(&self, event: Event) {
        APPLIED_EVENTS.fetch_add(1, Ordering::Relaxed);
        if matches!(event, Event::Claim(_)) {
            APPLIED_CLAIMS.fetch_add(1, Ordering::Relaxed);
        }
        match event {
            Event::Observe(path, op, outcome) => self.store_observation(&path, op, outcome),
            Event::Taint(kind, detail) => self.store_taint(kind, detail),
            Event::Provisional(detail) => {
                lock(&self.provisional).insert(detail);
            }
            Event::ProvisionalNetwork(key, details) => {
                lock(&self.provisional_network)
                    .entry(key)
                    .or_default()
                    .extend(details);
            }
            Event::Env(name, observation) => self.store_env(&name, observation),
            Event::Claim(claim) => self.apply_claim(claim),
            Event::Supersede(path) => self.store_supersede(&path),
            Event::Selection(receipt) => self.store_selection(receipt),
            Event::SupersedeSelection(path, canonical) => {
                self.store_supersede_selection(&path, &canonical)
            }
        }
    }

    fn store_selection(&self, receipt: crate::repository_publication::Receipt) {
        let mut selections = lock(&self.selections);
        if let Some(previous) = selections.get(&receipt.canonical)
            && previous != &receipt
        {
            self.store_taint(
                Taint::Unstable,
                format!("publication selection @@{} changed", receipt.canonical),
            );
            return;
        }
        selections.insert(receipt.canonical.clone(), receipt);
    }

    /// A load unit's observations ([`commit`]): its events, and the
    /// captured sets it replayed (each at most once).
    fn apply_events(&self, events: Events) {
        for event in events.events {
            self.apply_event(event);
        }
        for child in &events.children {
            self.replay_captured(child);
        }
    }

    /// [`Self::apply_events`] into a private proof's recorder
    /// ([`record_private`]): the captured sets are copied, not consumed — a
    /// set is marked recorded (and its events freed) only by the window's
    /// recorder, so a set a proof replays still reaches the window where
    /// its own frame commits it. A set the window recorded already (its
    /// events freed) cannot be copied: the proof is tainted Unstable (a
    /// conservative miss) instead of proving with fewer inputs.
    fn apply_events_private(&self, events: Events) {
        for event in events.events {
            self.apply_event(event);
        }
        for child in &events.children {
            self.copy_captured(child);
        }
    }

    /// [`Self::apply_events_private`] of one captured set and those it
    /// holds.
    fn copy_captured(&self, captured: &Captured) {
        let guard = lock(&captured.events);
        if captured.is_recorded() && guard.is_empty() {
            drop(guard);
            self.store_taint(
                Taint::Unstable,
                "a private proof replayed a captured set the window recorded already".to_owned(),
            );
            return;
        }
        for event in &guard.events {
            match event {
                Event::Observe(path, op, outcome) => self.store_observation_ref(path, op, outcome),
                event => self.apply_event(event.clone()),
            }
        }
        let children = guard.children.clone();
        drop(guard);
        for child in &children {
            self.copy_captured(child);
        }
    }

    /// A captured set reaching the recorder ([`replay`]): its events and
    /// those of the sets it holds — once; a later replay is a no-op.
    fn replay_captured(&self, captured: &Captured) {
        if captured.recorded.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut guard = lock(&captured.events);
        if auditing() {
            // (The audit of dropped frames reads them.)
            self.apply_captured(&guard);
            return;
        }
        // Recorded: what memo entries keep is freed (~/code: REPO records
        // walked inside frames, held twice otherwise).
        let events = std::mem::take(&mut *guard);
        drop(guard);
        self.apply_captured(&events);
    }

    fn apply_captured(&self, events: &Events) {
        for event in &events.events {
            match event {
                Event::Observe(path, op, outcome) => {
                    APPLIED_EVENTS.fetch_add(1, Ordering::Relaxed);
                    self.store_observation_ref(path, op, outcome);
                }
                event => self.apply_event(event.clone()),
            }
        }
        for child in &events.children {
            self.replay_captured(child);
        }
    }

    /// Every manifest entry of `repositories` at the manifest's current
    /// lstat: a warm-reuse probe that lost its publication race (W6R: its
    /// observations are dropped with it) may have refreshed a manifest
    /// after the owner's claim was walked, and a dropped claim no longer
    /// restats it ([`Self::claim_tree`]).
    fn restat_manifests(&self, repositories: &mut [RepositoryRecord]) {
        for record in repositories {
            restat_manifest(record, self.window_start_ns);
        }
    }
}

// ---- the hooks that keep a recording the threads-1 one (W6R) ---------------

/// The places where what loading workers observe joins the recording at
/// the sequential engine's point (docs/ANALYSIS_SNAPSHOT_RECORDING.md,
/// "Recording with phase-1 prefetch"). Each can be switched off for tests
/// that prove a fixture needs it (`BAZEL_RS_DEBUG_W6R_OFF=bzl,probe,...`,
/// a debug switch: a run with it is never saved, the record mode reports
/// the test-hook taint).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// `unit`: a loading worker's load unit records into its frame,
    /// committed with the unit (off: into the recorder at once).
    Unit,
    /// `bzl`: a shared `.bzl` cache hit replays the entry's set.
    Bzl,
    /// `ignored`: an ignored-subdirectories hit replays the entry's set.
    Ignored,
    /// `probe`: a root that begins to count replays its probe's set.
    Probe,
    /// `env`: every repository-environment lookup records the value.
    Env,
    /// `spec`: an ordinary spec-key hit replays the key's set.
    Spec,
    /// `link`: the link policy holds the sequential roots while recording.
    Link,
    /// `canon`: the link policy's canonical forms are recorded once, at
    /// the end of planning (off: where it takes them).
    Canon,
}

impl Hook {
    fn bit(self) -> u32 {
        1 << (self as u32)
    }

    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "unit" => Self::Unit,
            "bzl" => Self::Bzl,
            "ignored" => Self::Ignored,
            "probe" => Self::Probe,
            "env" => Self::Env,
            "spec" => Self::Spec,
            "link" => Self::Link,
            "canon" => Self::Canon,
            _ => return None,
        })
    }
}

/// The hooks `BAZEL_RS_DEBUG_W6R_OFF` switches off.
fn hooks_off() -> u32 {
    static OFF: OnceLock<u32> = OnceLock::new();
    *OFF.get_or_init(|| {
        std::env::var("BAZEL_RS_DEBUG_W6R_OFF")
            .map(|names| {
                names
                    .split(',')
                    .filter_map(|name| Hook::named(name.trim()))
                    .fold(0, |off, hook| off | hook.bit())
            })
            .unwrap_or(0)
    })
}

#[cfg(test)]
thread_local! {
    /// Unit tests: the hooks off on this thread ([`tests_support::hook_off`]).
    static THREAD_HOOKS_OFF: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `hook` is on (always, unless a test switched it off).
#[inline]
pub fn hook(hook: Hook) -> bool {
    #[cfg(test)]
    if THREAD_HOOKS_OFF.with(std::cell::Cell::get) & hook.bit() != 0 {
        return false;
    }
    hooks_off() & hook.bit() == 0
}

// ---- frames (W6R) ----------------------------------------------------------

/// One event observed inside a frame, held until it reaches the recorder.
#[derive(Clone, Debug)]
enum Event {
    Observe(PathBuf, Op, Outcome),
    Taint(Taint, String),
    /// [`provisional_taint`].
    Provisional(String),
    /// [`HeldTaint::provisional`]: its confirmation key and details.
    ProvisionalNetwork(String, Vec<String>),
    Env(OsString, EnvObservation),
    Claim(ClaimEvent),
    /// [`supersede`].
    Supersede(PathBuf),
    Selection(crate::repository_publication::Receipt),
    SupersedeSelection(PathBuf, String),
}

/// A repository tree claim observed inside a frame ([`Recorder::claim_tree`]).
#[derive(Clone, Debug)]
struct ClaimEvent {
    claim: Claim,
    kind: &'static str,
    name: String,
    root: PathBuf,
    manifest: Option<PathBuf>,
    /// The REPO record walked by the observing thread; `None` for a local
    /// claim, or when the recorder already had the tree's owner.
    record: Option<Arc<RepositoryRecord>>,
}

/// The events of a frame, and the captured sets it replayed or whose
/// capture it enclosed (each once).
#[derive(Debug, Default)]
struct Events {
    events: Vec<Event>,
    children: Vec<Arc<Captured>>,
}

impl Events {
    /// Without the vectors' growth room (a set held until a merge).
    fn shrink(&mut self) {
        self.events.shrink_to_fit();
        self.children.shrink_to_fit();
    }

    fn is_empty(&self) -> bool {
        self.events.is_empty() && self.children.is_empty()
    }

    /// Whether the events (or a set they hold not recorded yet) include
    /// one whose effect depends on the order of the recorder's commits:
    /// supersessions (they forget what came before), provisional taints
    /// (confirmed later), taints (their details are capped, first come
    /// first kept). Tree claims and selections are decided by rules that
    /// do not depend on their order (an owner's claim replaces a
    /// crossing's whichever came first; a second, different selection is
    /// Unstable either way).
    fn order_dependent(&self) -> bool {
        self.events.iter().any(|event| {
            matches!(
                event,
                Event::SupersedeSelection(..)
                    | Event::Supersede(_)
                    | Event::Provisional(_)
                    | Event::ProvisionalNetwork(..)
                    | Event::Taint(..)
            )
        }) || self
            .children
            .iter()
            .any(|child| child.order_dependent && !child.recorded.load(Ordering::Acquire))
    }

    /// Whether the events (or a set they hold not recorded yet) forget an
    /// earlier observation ([`supersede`], [`supersede_selection`]):
    /// ordered after every commit before them, the background ones
    /// included.
    fn supersedes(&self) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event, Event::Supersede(_) | Event::SupersedeSelection(..)))
            || self
                .children
                .iter()
                .any(|child| child.supersedes && !child.recorded.load(Ordering::Acquire))
    }

    /// The order-dependent part (applied in the caller's order) and the
    /// rest (observations, environment digests, claims, selections: any
    /// order): a set
    /// holding an order-dependent event goes whole with the first.
    fn split_order_dependent(self) -> (Events, Events) {
        let mut ordered = Events::default();
        let mut free = Events::default();
        for event in self.events {
            match event {
                Event::Observe(..) | Event::Env(..) | Event::Claim(_) | Event::Selection(_) => {
                    free.events.push(event)
                }
                event => ordered.events.push(event),
            }
        }
        for child in self.children {
            if child.order_dependent && !child.recorded.load(Ordering::Acquire) {
                ordered.children.push(child);
            } else {
                free.children.push(child);
            }
        }
        (ordered, free)
    }

    fn add_child(&mut self, child: Arc<Captured>) {
        if !self.children.iter().any(|known| Arc::ptr_eq(known, &child)) {
            self.children.push(child);
        }
    }

    fn append(&mut self, other: Events) {
        self.events.extend(other.events);
        for child in other.children {
            self.add_child(child);
        }
    }
}

/// What a memo's miss observed ([`capture`]), kept with the memo entry, or
/// what a warm-reuse probe observed ([`capture_detached`]), kept with its
/// publication: replayed ([`replay`]) wherever the sequential engine's
/// lookup hits the entry or obtains the published root — into the hitting
/// unit's frame, or into the recorder, where it lands at most once.
#[derive(Debug)]
pub struct Captured {
    /// Its events, until they reached the recorder (then dropped: a later
    /// replay is a no-op; kept while dropped frames are audited).
    events: Mutex<Events>,
    /// Its events reached the recorder.
    recorded: AtomicBool,
    /// It holds events whose effect depends on the order they reach the
    /// recorder in ([`Events::order_dependent`]).
    order_dependent: bool,
    /// Of them, a supersession ([`Events::supersedes`]).
    supersedes: bool,
}

impl Captured {
    /// Whether its events reached the recorder (a frame that holds it
    /// committed, or a replay outside every frame).
    pub fn is_recorded(&self) -> bool {
        self.recorded.load(Ordering::Acquire)
    }

    fn new(mut events: Events) -> Arc<Self> {
        // Held until its frame's owner merges (a worker's analysis waiting
        // for the cursor): without the growth room of its recording.
        events.shrink();
        let order_dependent = events.order_dependent();
        let supersedes = events.supersedes();
        Arc::new(Self {
            events: Mutex::new(events),
            recorded: AtomicBool::new(false),
            order_dependent,
            supersedes,
        })
    }

    /// Both sets as one (`None` when both are empty).
    pub fn join(
        first: Option<Arc<Captured>>,
        second: Option<Arc<Captured>>,
    ) -> Option<Arc<Captured>> {
        match (first, second) {
            (Some(first), Some(second)) => {
                let mut events = Events::default();
                events.add_child(first);
                events.add_child(second);
                Some(Self::new(events))
            }
            (one, None) | (None, one) => one,
        }
    }

    /// An empty set, distinct from every other (tests of who stores
    /// which set).
    #[cfg(test)]
    pub(crate) fn for_test() -> Arc<Self> {
        Self::new(Events::default())
    }
}

/// A load unit's observations ([`unit_scope`]): committed by the
/// coordinator with the unit ([`commit`]), dropped with it otherwise.
#[derive(Debug, Default)]
pub struct Observations(Events);

impl Observations {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether they hold an event whose effect depends on the order the
    /// recorder's commits come in ([`Events::order_dependent`]).
    pub fn order_dependent(&self) -> bool {
        self.0.order_dependent()
    }

    /// Add `other`'s events after these.
    pub fn append(&mut self, other: Observations) {
        self.0.append(other.0);
    }

    /// Without the plan-dependent taints (action registrations:
    /// [`Taint::plan_dependent`]) of the work they observed: that work was
    /// discarded and is done again, which registers its actions once more
    /// (the count of a registration taint is that of the plan's actions).
    pub fn without_registrations(mut self) -> Self {
        self.0
            .events
            .retain(|event| !matches!(event, Event::Taint(kind, _) if kind.plan_dependent()));
        self
    }

    /// These events as a captured set (`None` when empty): a memo entry
    /// computed in a frame keeps it, and every hit replays it
    /// ([`replay`]; an evaluator lookup, `BAZEL_RS_ANALYSIS=eval`).
    pub fn into_captured(self) -> Option<Arc<Captured>> {
        (!self.is_empty()).then(|| Captured::new(self.0))
    }

    /// A captured set as a frame's observations (committed at most once
    /// wherever else it is replayed too).
    pub fn of_captured(captured: &Arc<Captured>) -> Self {
        let mut events = Events::default();
        events.add_child(Arc::clone(captured));
        Self(events)
    }
}

thread_local! {
    /// This thread's open frames, innermost last: a load unit's
    /// ([`unit_scope`]) or a capture's ([`capture`], [`capture_detached`],
    /// [`discard`]); what closes a frame decides where its events go.
    static FRAMES: RefCell<Vec<Events>> = const { RefCell::new(Vec::new()) };
}

/// Whether this thread has an open frame.
pub(crate) fn in_frame() -> bool {
    FRAMES.with(|frames| !frames.borrow().is_empty())
}

/// Run `f` with this thread's open frames set aside: what it observes and
/// commits goes where it would on a thread with no frame open (the
/// recorder; frames `f` opens itself work as usual), then the frames are
/// back as they were (also when `f` panics).
///
/// The evaluator's linearization and pass-2 walks (`Coord::linearize`,
/// `Coord::with_engine`) run on the sequential thread, sometimes inside a
/// running attempt's frame (a node whose need linearizes first: a
/// config_setting's planned feature flag). What the walk observes and the
/// merges of a frozen walk commit belong to the walk, whose results stay
/// whatever becomes of that attempt: in its frame they would be dropped
/// with an abandoned attempt (or a node the tape never replays) while the
/// memos they back (a merged source's path, a loaded package) stay.
///
/// The invariant: no frame opened before the call may be closed or dropped
/// during `f` (a guard moved into `f`, a `UnitScope` finished there): its
/// depth indexes the stack set aside, and its events would go to `f`'s
/// stack. Frames are scoped guards, so this holds unless a guard is moved
/// into `f`; debug builds check it ([`FrameGuard::stack`]). Frames `f`
/// opens must close before it returns (also checked).
pub(crate) fn outside_frames<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(Vec<Events>, u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            STACK.with(|stack| stack.set(self.1));
            let saved = std::mem::take(&mut self.0);
            let _ = FRAMES.try_with(|frames| {
                if let Ok(mut frames) = frames.try_borrow_mut() {
                    debug_assert!(
                        frames.is_empty() || std::thread::panicking(),
                        "a frame opened outside frames was left open"
                    );
                    *frames = saved;
                }
            });
        }
    }
    let saved = FRAMES.with(|frames| std::mem::take(&mut *frames.borrow_mut()));
    let stack = STACKS.with(|stacks| {
        stacks.set(stacks.get() + 1);
        stacks.get()
    });
    let _restore = Restore(saved, STACK.with(|current| current.replace(stack)));
    f()
}

/// Add `event` to this thread's innermost frame (see [`Recorder::redirected`]).
fn push_event(event: Event) {
    FRAMES.with(|frames| {
        if let Some(frame) = frames.borrow_mut().last_mut() {
            frame.events.push(event);
        }
    });
}

/// Hand `captured` to this thread's innermost frame; `Err` (with it) when
/// none is open.
fn to_frame(captured: Arc<Captured>) -> Result<(), Arc<Captured>> {
    FRAMES.with(|frames| match frames.borrow_mut().last_mut() {
        Some(frame) => {
            frame.add_child(captured);
            Ok(())
        }
        None => Err(captured),
    })
}

/// One open frame of this thread; closed (with everything opened above it)
/// when dropped unfinished — a panic or an early return discards it.
struct FrameGuard {
    depth: usize,
    open: bool,
    /// The frame stack it was opened on ([`STACK`]): closing or dropping it
    /// inside an [`outside_frames`] call that began after it opened is a
    /// bug (its depth indexes the set-aside stack), checked in debug builds.
    stack: u64,
}

thread_local! {
    /// This thread's current frame stack: 0, or the stack an
    /// [`outside_frames`] call runs on (each call a new number).
    static STACK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The last number [`outside_frames`] gave a stack on this thread.
    static STACKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// [`FrameGuard::stack`]'s check (debug builds; not while unwinding).
fn check_stack(stack: u64) {
    debug_assert!(
        std::thread::panicking() || STACK.with(std::cell::Cell::get) == stack,
        "internal error: a frame opened outside an outside_frames call was closed inside it"
    );
}

impl FrameGuard {
    /// Open a frame while recording; `None` otherwise.
    fn open() -> Option<Self> {
        if !recording() {
            return None;
        }
        let depth = FRAMES.with(|frames| {
            let mut frames = frames.borrow_mut();
            frames.push(Events::default());
            frames.len() - 1
        });
        Some(Self {
            depth,
            open: true,
            stack: STACK.with(std::cell::Cell::get),
        })
    }

    /// Close the frame: its events.
    fn close(mut self) -> Events {
        self.open = false;
        check_stack(self.stack);
        FRAMES.with(|frames| {
            let mut frames = frames.borrow_mut();
            debug_assert_eq!(frames.len(), self.depth + 1, "frames close innermost first");
            frames.truncate(self.depth + 1);
            frames.pop().unwrap_or_default()
        })
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        if self.open {
            check_stack(self.stack);
            let _ = FRAMES.try_with(|frames| {
                if let Ok(mut frames) = frames.try_borrow_mut() {
                    frames.truncate(self.depth);
                }
            });
        }
    }
}

/// A load unit's frame (crate::package::evaluate_load_unit on a loading
/// worker): what the unit observes stays in it until [`UnitScope::finish`]
/// hands it to the unit.
pub struct UnitScope(Option<FrameGuard>);

/// Open a load unit's frame on this thread while recording (an inert scope
/// otherwise).
pub fn unit_scope() -> UnitScope {
    UnitScope(FrameGuard::open())
}

impl UnitScope {
    /// Close the frame: what the unit observed, for its commit.
    pub fn finish(self) -> Observations {
        let mut events = self.0.map(FrameGuard::close).unwrap_or_default();
        // Held until the unit's owner merges (a worker's analysis waiting
        // for the cursor): without the growth room of its recording.
        events.shrink();
        Observations(events)
    }
}

/// Commit a load unit's observations where the sequential engine loads the
/// package (Engine::commit_load_unit): into this thread's innermost frame,
/// else into the recorder (each captured set it holds at most once).
pub fn commit(observations: Observations) {
    if observations.is_empty() {
        return;
    }
    let events = FRAMES.with(|frames| match frames.borrow_mut().last_mut() {
        Some(frame) => {
            frame.append(observations.0);
            None
        }
        None => Some(observations.0),
    });
    if let Some(events) = events
        && let Some(recorder) = active()
    {
        recorder.apply_events(events);
    }
}

/// Commit a finished evaluator attempt's observations into the recorder
/// itself, whatever frames this thread has open (BAZEL_RS_ANALYSIS=eval on
/// the pool: an attempt nested in another one's is done whatever becomes
/// of the outer attempt; the recorder is a set, so the time of the commit
/// does not matter). Applied by background threads (the evaluator's
/// coordinator applies its tape without waiting for them); every reader of
/// the recorder waits for them first ([`wait_commits`]).
pub fn commit_to_recorder(observations: Observations) {
    if observations.is_empty() {
        return;
    }
    if let Some(recorder) = active() {
        // Events whose effect depends on the order of the commits reach
        // the recorder in the caller's (the tape's) order: at once (their
        // order is among themselves: the background commits hold none); a
        // supersession after the background commits sent before it (it
        // forgets what they observed).
        if observations.0.order_dependent() {
            if observations.0.supersedes() {
                wait_commits();
                recorder.apply_events(observations.0);
                return;
            }
            let (ordered, free) = observations.0.split_order_dependent();
            recorder.apply_events(ordered);
            if !free.is_empty() {
                committer().send(recorder, free);
            }
            return;
        }
        committer().send(recorder, observations.0);
    }
}

/// The threads applying [`commit_to_recorder`]'s commits (the recorder's
/// shards take them side by side).
const COMMIT_THREADS: usize = 6;

/// The frame events applied to recorders (diagnostics:
/// `BAZEL_RS_EVAL_STATS`).
pub static APPLIED_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Of them, tree claims.
pub static APPLIED_CLAIMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long readers waited for the background commits (µs; diagnostics:
/// `BAZEL_RS_EVAL_STATS`).
pub static COMMIT_WAIT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The background commits of [`commit_to_recorder`].
struct Committer {
    sender: Mutex<mpsc::Sender<(&'static Recorder, Events)>>,
    /// Commits sent and not applied yet.
    pending: Mutex<usize>,
    applied: std::sync::Condvar,
}

impl Committer {
    fn send(&'static self, recorder: &'static Recorder, events: Events) {
        *lock(&self.pending) += 1;
        if let Err(mpsc::SendError((recorder, events))) =
            lock(&self.sender).send((recorder, events))
        {
            recorder.apply_events(events);
            self.done();
        }
    }

    fn done(&self) {
        let mut pending = lock(&self.pending);
        *pending -= 1;
        if *pending == 0 {
            self.applied.notify_all();
        }
    }
}

static COMMITTER_SLOT: OnceLock<Committer> = OnceLock::new();

fn committer() -> &'static Committer {
    COMMITTER_SLOT.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<(&'static Recorder, Events)>();
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..COMMIT_THREADS {
            let receiver = Arc::clone(&receiver);
            let _ = std::thread::Builder::new()
                .name(format!("recorder-commit-{index}"))
                .spawn(move || {
                    loop {
                        let next = lock(&receiver).recv();
                        let Ok((recorder, events)) = next else {
                            return;
                        };
                        // Done also when the apply panics (the readers
                        // waiting then fail instead of hanging).
                        let _done = CommitDone;
                        recorder.apply_events(events);
                    }
                });
        }
        Committer {
            sender: Mutex::new(sender),
            pending: Mutex::new(0),
            applied: std::sync::Condvar::new(),
        }
    })
}

/// Adds the time since `started` to [`COMMIT_WAIT_US`] when dropped.
fn scopeguard_wait(started: Instant) -> impl Drop {
    struct Waited(Instant);
    impl Drop for Waited {
        fn drop(&mut self) {
            COMMIT_WAIT_US.fetch_add(self.0.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
    Waited(started)
}

/// Marks one background commit applied when dropped (also by a panic:
/// [`COMMIT_FAILED`]).
struct CommitDone;

impl Drop for CommitDone {
    fn drop(&mut self) {
        if std::thread::panicking() {
            COMMIT_FAILED.store(true, Ordering::SeqCst);
        }
        if let Some(committer) = COMMITTER_SLOT.get() {
            committer.done();
        }
    }
}

/// A background commit panicked: the recording is incomplete, and every
/// later reader panics too (the process ends as an internal error).
static COMMIT_FAILED: AtomicBool = AtomicBool::new(false);

/// Wait until every [`commit_to_recorder`] so far reached the recorder.
pub fn wait_commits() {
    let committer = committer();
    let mut pending = lock(&committer.pending);
    if *pending == 0 {
        return;
    }
    let started = Instant::now();
    let _waited = scopeguard_wait(started);
    while *pending > 0 {
        pending = committer
            .applied
            .wait(pending)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    drop(pending);
    assert!(
        !COMMIT_FAILED.load(Ordering::SeqCst),
        "internal error: a background commit of the analysis snapshot's recording panicked"
    );
}

/// Run `f` capturing what it observes (a memo's miss): the set is handed to
/// the enclosing frame (or the recorder) when `f` returns, as if observed
/// there, and returned for the memo entry, whose hits [`replay`] it.
/// `None` while not recording or when `f` observed nothing.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Option<Arc<Captured>>) {
    let Some(frame) = FrameGuard::open() else {
        return (f(), None);
    };
    let result = f();
    let events = frame.close();
    if events.is_empty() {
        return (result, None);
    }
    let captured = Captured::new(events);
    replay(&captured);
    (result, Some(captured))
}

/// [`capture`] that hands nothing to the enclosing frame: a warm-reuse
/// probe's observations travel with its publication only
/// (crate::repository_demand::DemandSlot::observations).
pub fn capture_detached<R>(f: impl FnOnce() -> R) -> (R, Option<Arc<Captured>>) {
    let Some(frame) = FrameGuard::open() else {
        return (f(), None);
    };
    let result = f();
    let events = frame.close();
    (result, (!events.is_empty()).then(|| Captured::new(events)))
}

/// Run `f` — work done again whose first run's observations reached the
/// recording with its action registrations (a worker's compute whose delta
/// is built again from a second, identical compute) — and commit what it
/// observes without its registrations
/// ([`Observations::without_registrations`]): a plan-dependent taint
/// counts the plan's actions once.
pub fn redone<R>(f: impl FnOnce() -> R) -> R {
    let scope = unit_scope();
    let result = f();
    commit(scope.finish().without_registrations());
    result
}

/// Run `f` dropping what it observes (a coordinator-side hint).
pub fn discard<R>(f: impl FnOnce() -> R) -> R {
    let frame = FrameGuard::open();
    let result = f();
    if let Some(frame) = frame {
        drop(frame.close());
    }
    result
}

/// Replay what a memo entry or a publication captured where the sequential
/// engine hits it: into this thread's innermost frame, else into the
/// recorder (at most once there).
pub fn replay(captured: &Arc<Captured>) {
    if let Err(captured) = to_frame(captured.clone())
        && let Some(recorder) = active()
    {
        recorder.replay_captured(&captured);
    }
}

/// [`replay`] of an optional set.
pub fn replay_some(captured: Option<&Arc<Captured>>) {
    if let Some(captured) = captured {
        replay(captured);
    }
}

/// The manifest entry of `record` at the manifest's current lstat (see
/// `Recorder::claim_tree`).
fn restat_manifest(record: &mut RepositoryRecord, window_start_ns: i64) {
    let Some(manifest) = &record.manifest else {
        return;
    };
    let state = match fs::symlink_metadata(manifest) {
        Ok(metadata) => Ok((FileKind::of(metadata.file_type()), StatKey::of(&metadata))),
        Err(error) => Err(errno(&error)),
    };
    let racy = matches!(&state, Ok((_, key)) if key.racy(window_start_ns));
    if let Some(entry) = record
        .entries
        .iter_mut()
        .find(|entry| entry.path == *manifest)
    {
        entry.state = state;
        entry.racy = racy;
    }
}

// ---- the window ------------------------------------------------------------

/// The directories [`open_window`] creates ([`create_with_window`]).
static WINDOW_DIRECTORIES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Have [`open_window`] create `directories` (best effort, like
/// `mkdir -p`) before it opens: the CLI's repository store
/// (`<cache>/repositories`) and so the cache root. Planning records their
/// CANON at its end (crate::repository::RepositorySet::record_link_anchors)
/// while background workers — speculative fetches, module-root warm-ups,
/// registry prefetches — may create them at any moment of the window: an
/// outcome depending on which thread came first would make the recording
/// nondeterministic (a verify-mode mismatch, a spurious miss). Created
/// before the window opens, the recording always finds them (unless the
/// cache cannot be written, when no worker can create them either).
/// Only a recording command creates them: no window, no directories.
pub fn create_with_window(directories: impl IntoIterator<Item = PathBuf>) {
    WINDOW_DIRECTORIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extend(directories);
}

/// Open the process's recording window (once per process). Returns false
/// when a window was already opened.
pub fn open_window() -> bool {
    // Before the window starts: a directory created here is no change
    // inside the window (no racy stat key of its parent).
    for directory in WINDOW_DIRECTORIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
    {
        // Not an observation: what the window's observations find in place.
        let _ = fs::create_dir_all(directory);
    }
    // A cache made just now is this command's: registered and locked
    // (crate::cache_gc::adopt).
    crate::cache_gc::adopt();
    if RECORDER
        .set(Recorder {
            global: true,
            ..Recorder::framed(now_ns())
        })
        .is_err()
    {
        return false;
    }
    let _ = fs::symlink_metadata(MARKER_OPEN);
    RECORDING.store(true, Ordering::SeqCst);
    true
}

/// The paths a repository's or a module extension's recorded inputs named
/// while the window was open (crate::repository_ctx's recorded states):
/// (path, its tree: a `watch_tree` directory, everything below counts).
/// Incremental analysis (crate::snapshot::incremental) never attributes a
/// change of one of them to a package: the repository may change.
/// The third element names the repository whose execution or warm check
/// observed it ([`repository_owner`]; `None`: a module extension or
/// unknown).
#[allow(clippy::type_complexity)]
static REPOSITORY_INPUTS: Mutex<BTreeSet<(PathBuf, bool, Option<String>)>> =
    Mutex::new(BTreeSet::new());

thread_local! {
    /// The repositories being executed or checked on this thread,
    /// innermost last ([`repository_owner`]).
    static REPOSITORY_OWNERS: std::cell::RefCell<Vec<Option<String>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// While alive, recorded inputs noted on this thread belong to the
/// repository `canonical` (`None`: to something else, a module extension).
pub struct RepositoryOwner(());

impl Drop for RepositoryOwner {
    fn drop(&mut self) {
        REPOSITORY_OWNERS.with(|owners| {
            owners.borrow_mut().pop();
        });
    }
}

/// [`RepositoryOwner`] of `canonical`.
pub fn repository_owner(canonical: Option<&str>) -> RepositoryOwner {
    REPOSITORY_OWNERS.with(|owners| owners.borrow_mut().push(canonical.map(str::to_owned)));
    RepositoryOwner(())
}

/// A recorded input of a repository or extension was observed (see
/// [`REPOSITORY_INPUTS`]); outside the window nothing is kept.
pub fn note_repository_input(path: &Path, tree: bool) {
    if recording() && !PRIVATE_RECORDING.with(std::cell::Cell::get) {
        let owner = REPOSITORY_OWNERS.with(|owners| owners.borrow().last().cloned().flatten());
        lock(&REPOSITORY_INPUTS).insert((path.to_path_buf(), tree, owner));
    }
}

/// The repository inputs noted so far (see [`note_repository_input`]).
pub fn repository_inputs() -> Vec<(PathBuf, bool, Option<String>)> {
    lock(&REPOSITORY_INPUTS).iter().cloned().collect()
}

// ---- the dropped-frames audit (eval-record review) -----------------------

/// The observations of frames the evaluator dropped (its nodes the tape
/// never replayed), by the dropper's kind: checked against the recording
/// when the window closes ([`audit_dropped`]).
#[allow(clippy::type_complexity)]
static AUDIT: Mutex<Vec<(&'static str, PathBuf, Op, Outcome)>> = Mutex::new(Vec::new());

/// Whether dropped frames are audited: `BAZEL_RS_EVAL_STATS` or
/// `BAZEL_RS_EVAL_AUDIT=1` (the report on the diagnostics stream), or a
/// binary built with `BAZEL_RS_DEFAULT_EVAL_AUDIT_LOG=<file>` (the test
/// suites' audit run: one line per window appended to the file).
pub fn auditing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // snapshot-unrecorded: diagnostics switches; they change nothing the analysis computes.
        std::env::var_os("BAZEL_RS_EVAL_STATS").is_some()
            || std::env::var_os("BAZEL_RS_EVAL_AUDIT").is_some_and(|value| value == "1")
            || option_env!("BAZEL_RS_DEFAULT_EVAL_AUDIT_LOG").is_some()
    })
}

/// Keep the observations of a frame the evaluator drops (a node of kind
/// `kind` the tape never replayed) for the window's audit.
pub fn audit_dropped(kind: &'static str, observations: &Observations) {
    if !auditing() || observations.is_empty() {
        return;
    }
    fn flatten(
        kind: &'static str,
        events: &Events,
        into: &mut Vec<(&'static str, PathBuf, Op, Outcome)>,
    ) {
        for event in &events.events {
            if let Event::Observe(path, op, outcome) = event {
                into.push((kind, path.clone(), op.clone(), outcome.clone()));
            }
        }
        for child in &events.children {
            flatten(kind, &lock(&child.events), into);
        }
    }
    flatten(kind, &observations.0, &mut lock(&AUDIT));
}

/// The audit of the dropped frames against what `recorder` holds: per
/// kind, the observations dropped and those of them not in the recording
/// (`None`: nothing was dropped).
fn audit_report(recorder: &Recorder) -> Option<String> {
    let dropped = std::mem::take(&mut *lock(&AUDIT));
    if dropped.is_empty() {
        return None;
    }
    let mut kinds: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    let mut first_missing = None;
    for (kind, path, op, outcome) in dropped {
        let present = lock(&recorder.shards[shard_of(&path)])
            .get(&path)
            .is_some_and(|seen| {
                seen.iter()
                    .any(|seen| seen.op == op && seen.outcome == outcome)
            });
        let entry = kinds.entry(kind).or_default();
        entry.0 += 1;
        if !present {
            entry.1 += 1;
            first_missing.get_or_insert_with(|| {
                format!("{kind} {} {}", op.name(), escape(path.as_os_str()))
            });
        }
    }
    let missing: usize = kinds.values().map(|(_, missing)| missing).sum();
    // The kinds whose value the engine keeps for phase 2 (a memo: a hit
    // there observes nothing). A configured target, a package or a lookup
    // the tape never used is not the engine's: phase 2 observes it itself
    // if it needs it, as the walk does.
    let memos: usize = kinds
        .iter()
        .filter(|(kind, _)| !matches!(**kind, "CT1" | "Pkg" | "Tgt" | "CsMatch"))
        .map(|(_, (_, missing))| missing)
        .sum();
    let by_kind: Vec<String> = kinds
        .iter()
        .map(|(kind, (dropped, missing))| format!("{kind} {dropped}/{missing}"))
        .collect();
    Some(format!(
        "eval audit: observations of dropped frames (kind dropped/not recorded): {}; not recorded {missing}, of memos {memos}{}",
        by_kind.join(", "),
        first_missing
            .map(|first| format!(", first: {first}"))
            .unwrap_or_default()
    ))
}

/// Close the window (idempotent): planning ended. Later calls record nothing.
pub fn close_window() {
    wait_commits();
    if let Some(recorder) = active()
        && let Some(report) = audit_report(recorder)
    {
        // snapshot-unrecorded: diagnostics switches; they change nothing the analysis computes.
        if std::env::var_os("BAZEL_RS_EVAL_STATS").is_some()
            || std::env::var_os("BAZEL_RS_EVAL_AUDIT").is_some_and(|value| value == "1")
        {
            diag(&report);
        }
        if let Some(log) = option_env!("BAZEL_RS_DEFAULT_EVAL_AUDIT_LOG") {
            use std::io::Write as _;
            let directory = std::env::current_dir().unwrap_or_default();
            // snapshot-unrecorded: a test-suite diagnostics log, written after the window.
            if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(log) {
                let _ = writeln!(file, "{} {report}", escape(directory.as_os_str()));
            }
        }
    }
    if RECORDING.swap(false, Ordering::SeqCst) {
        if let Some(recorder) = RECORDER.get() {
            *lock(&recorder.window) = Some(recorder.started.elapsed());
        }
        let _ = fs::symlink_metadata(MARKER_CLOSE);
    }
}

/// The recorder of this process's window, open or closed.
pub fn recorder() -> Option<&'static Recorder> {
    wait_commits();
    RECORDER.get()
}

// ---- the facade ------------------------------------------------------------

/// [`fs::read`], recording READ.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    match active() {
        None => fs::read(path),
        Some(recorder) => recorder.read(path),
    }
}

/// Which step of [`read_staged`] failed.
#[derive(Debug)]
pub enum ReadError {
    /// Opening the file.
    Open(io::Error),
    /// Reading its contents.
    Read(io::Error),
}

impl ReadError {
    pub fn into_inner(self) -> io::Error {
        match self {
            Self::Open(error) | Self::Read(error) => error,
        }
    }
}

/// `File::open` then `read_to_end` (no size hint), with the failing step
/// kept apart for callers whose messages distinguish them; recording READ.
pub fn read_staged(path: impl AsRef<Path>) -> Result<Vec<u8>, ReadError> {
    let path = path.as_ref();
    match active() {
        None => {
            let mut file = fs::File::open(path).map_err(ReadError::Open)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(ReadError::Read)?;
            Ok(bytes)
        }
        Some(recorder) => recorder.read_staged(path),
    }
}

/// [`fs::read_to_string`], recording READ (of the bytes, also when they are
/// not UTF-8: the same bytes give the same error).
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    match active() {
        None => fs::read_to_string(path),
        Some(recorder) => String::from_utf8(recorder.read(path)?).map_err(|_| {
            // std's io::Error::INVALID_UTF8 (default_read_to_string).
            io::Error::new(
                io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        }),
    }
}

/// The SHA-256 of a file's contents, streamed (constant memory), recording
/// READ.
pub fn sha256_file(path: impl AsRef<Path>) -> io::Result<[u8; 32]> {
    let path = path.as_ref();
    match active() {
        None => {
            let mut digest = Sha256::new();
            io::copy(&mut fs::File::open(path)?, &mut digest)?;
            Ok(digest.finalize().into())
        }
        Some(recorder) => recorder.sha256_file(path),
    }
}

/// [`fs::metadata`] (following symlinks), recording STAT (the type class).
pub fn metadata(path: impl AsRef<Path>) -> io::Result<fs::Metadata> {
    let path = path.as_ref();
    let result = fs::metadata(path);
    if let Some(recorder) = active() {
        let outcome = match &result {
            Ok(metadata) => Outcome::Kind(FileKind::of(metadata.file_type())),
            Err(error) => Outcome::Error(errno(error)),
        };
        recorder.observe(path, Op::Stat, outcome);
    }
    result
}

/// [`fs::symlink_metadata`], recording LSTAT (the type class; a symlink's
/// target).
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<fs::Metadata> {
    let path = path.as_ref();
    let result = fs::symlink_metadata(path);
    if let Some(recorder) = active() {
        recorder.observe_lstat(path, &result);
    }
    result
}

/// [`Path::exists`] (following symlinks), recording STAT.
pub fn exists(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok()
}

/// [`Path::is_file`] (following symlinks), recording STAT.
pub fn is_file(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// [`Path::is_dir`] (following symlinks), recording STAT.
pub fn is_dir(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// [`fs::canonicalize`], recording CANON.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    let result = fs::canonicalize(path);
    if let Some(recorder) = active() {
        let outcome = match &result {
            Ok(resolved) => Outcome::Path(resolved.clone()),
            Err(error) => Outcome::Error(errno(error)),
        };
        recorder.observe(path, Op::Canon, outcome);
    }
    result
}

/// [`fs::read_link`], recording READLINK.
pub fn read_link(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    let result = fs::read_link(path);
    if let Some(recorder) = active() {
        let outcome = match &result {
            Ok(target) => Outcome::Path(target.clone()),
            Err(error) => Outcome::Error(errno(error)),
        };
        recorder.observe(path, Op::ReadLink, outcome);
    }
    result
}

/// An entry of a [`read_dir_projected`] listing. Unlike [`fs::DirEntry`],
/// which shares its directory stream (and so its open descriptor) with
/// every entry read from it, it owns its name and type: a listing kept
/// after the read (the glob walker queues the early-read listings of every
/// pending subdirectory, thousands in a large repository) holds no
/// descriptor, so loading under a low open-file limit does not run out.
#[derive(Debug)]
pub struct DirEntry {
    path: PathBuf,
    name: OsString,
    /// [`fs::DirEntry::file_type`] taken at the read (free with the
    /// dirent's `d_type`, an `lstat` of the entry otherwise).
    file_type: Result<fs::FileType, OwnedError>,
}

/// An [`io::Error`] kept to be returned again (it is not `Clone`).
#[derive(Debug)]
struct OwnedError {
    raw: Option<i32>,
    kind: io::ErrorKind,
    text: String,
}

impl OwnedError {
    fn of(error: &io::Error) -> Self {
        Self {
            raw: error.raw_os_error(),
            kind: error.kind(),
            text: error.to_string(),
        }
    }

    fn error(&self) -> io::Error {
        match self.raw {
            Some(raw) => io::Error::from_raw_os_error(raw),
            None => io::Error::new(self.kind, self.text.clone()),
        }
    }
}

impl DirEntry {
    fn of(entry: &fs::DirEntry) -> Self {
        Self {
            path: entry.path(),
            name: entry.file_name(),
            file_type: entry.file_type().map_err(|error| OwnedError::of(&error)),
        }
    }

    /// [`fs::DirEntry::file_name`].
    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    /// [`fs::DirEntry::path`].
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// [`fs::DirEntry::file_type`] (not following a symlink).
    pub fn file_type(&self) -> io::Result<fs::FileType> {
        self.file_type.as_ref().copied().map_err(OwnedError::error)
    }
}

/// [`fs::read_dir`] collected in directory order, with every entry's error
/// kept in place (callers report the first error exactly where they did
/// while iterating). While recording, only the entries `projection` keeps
/// are returned and recorded (READDIR with the projected digest); outside the
/// window every entry is returned — callers skip what the projection drops.
/// The directory's descriptor is closed when this returns ([`DirEntry`]);
/// its open is retried while the descriptor table is exhausted
/// (crate::fd_budget::retry).
pub fn read_dir_projected(
    directory: impl AsRef<Path>,
    projection: &Projection,
) -> io::Result<Vec<io::Result<DirEntry>>> {
    let directory = directory.as_ref();
    match active() {
        None => Ok(open_dir(directory)?
            .map(|entry| entry.map(|entry| DirEntry::of(&entry)))
            .collect()),
        Some(recorder) => recorder.read_dir_projected(directory, projection),
    }
}

/// [`fs::read_dir`] retried while the descriptor table is exhausted.
fn open_dir(directory: &Path) -> io::Result<fs::ReadDir> {
    crate::fd_budget::retry(|| fs::read_dir(directory))
}

// ---- semantic records ------------------------------------------------------

/// Record that `bytes` were read from `path` by code that must keep its own
/// reader (e.g. the repository store's no-follow, change-checked reads): READ
/// with the key of an lstat taken now. A change between that read and this
/// lstat is within the window, hence racy and content-checked on validation.
pub fn note_read(path: &Path, bytes: &[u8]) {
    note_read_as(path, bytes, Op::Read);
}

pub(crate) fn note_selection_read(path: &Path, bytes: &[u8], canonical: &str) {
    note_read_as(path, bytes, Op::SelectionRead(canonical.to_owned()));
}

/// The stat key a READ of `path` records (its lstat; the default when it
/// is absent), taken before the read.
pub fn stat_key(path: &Path) -> StatKey {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| StatKey::of(&metadata))
        .unwrap_or_default()
}

/// The recorder an end-of-command record goes to: the window's, or once it
/// closed the process's.
fn after_window() -> Option<&'static Recorder> {
    active().or_else(|| RECORDER.get())
}

/// Record the hidden lockfile `path` by the entries of the module
/// extensions `ids` ([`Op::LockfileEntries`], their digest `sha256`), once
/// the command decided what it writes (also after the window). `key`: the
/// file's stat key when the command read it, which validation may trust;
/// `None` when the command has yet to write it, so a validation always
/// parses it. The outcome depends on the arguments only: every save path
/// of a process may note it (the snapshot's save, the record report, a
/// cquery graph's save, a verify shadow), and a repeat changes nothing.
pub fn note_lockfile_entries(
    path: &Path,
    ids: impl IntoIterator<Item = String>,
    sha256: [u8; 32],
    key: Option<StatKey>,
) {
    let Some(recorder) = after_window() else {
        return;
    };
    let racy = key.as_ref().is_none_or(|key| recorder.racy(key));
    recorder.store_observation(
        path,
        Op::LockfileEntries(ids.into_iter().collect()),
        Outcome::Read {
            sha256,
            key: key.unwrap_or_default(),
            racy,
        },
    );
}

/// Record the workspace lockfile `path` as the command will leave it,
/// holding `bytes` (crate::registry_session::RegistrySession
/// ::note_written_lockfile, also after the window): what was recorded for
/// `path` — the READ of the bytes it replaces, or of their absence — is
/// superseded by a READ of `bytes` with no trusted stat key (racy), so a
/// validation reads and hashes the file. The outcome depends on the
/// arguments only: every save path may note it, and a repeat changes
/// nothing.
pub fn note_written_lockfile(path: &Path, bytes: &[u8]) {
    let Some(recorder) = after_window() else {
        return;
    };
    wait_commits();
    recorder.store_supersede(path);
    recorder.store_observation(
        path,
        Op::Read,
        Outcome::Read {
            sha256: sha256(bytes),
            key: StatKey::default(),
            racy: true,
        },
    );
}

/// Record a hidden lockfile the command read from a seed (crate::worktree)
/// and does not write: its own `path` was absent (STAT) and the seed's
/// bytes (`sha256`, read with stat key `key`) are what a later command
/// reads as long as it stays absent.
pub fn note_seeded_lockfile(path: &Path, seed: &Path, key: StatKey, sha256: [u8; 32]) {
    let Some(recorder) = after_window() else {
        return;
    };
    recorder.store_observation(path, Op::Stat, Outcome::Error(ENOENT));
    let racy = recorder.racy(&key);
    recorder.store_observation(seed, Op::Read, Outcome::Read { sha256, key, racy });
}

/// ENOENT (Linux), the errno an absent path's STAT records.
const ENOENT: i32 = 2;

pub(crate) fn note_selection_absent(path: &Path, canonical: &str) {
    if let Some(recorder) = active() {
        let outcome = match fs::symlink_metadata(path) {
            Err(error) => Outcome::Error(errno(&error)),
            Ok(metadata) => {
                recorder.taint(
                    Taint::Unstable,
                    format!(
                        "selection pointer {} appeared while choosing @@{canonical}",
                        escape(path.as_os_str())
                    ),
                );
                Outcome::Kind(FileKind::of(metadata.file_type()))
            }
        };
        recorder.observe(path, Op::SelectionAbsent(canonical.to_owned()), outcome);
    }
}

pub(crate) fn supersede_selection(path: &Path, canonical: &str) {
    if let Some(recorder) = active() {
        if recorder.redirected() {
            push_event(Event::SupersedeSelection(
                path.to_path_buf(),
                canonical.to_owned(),
            ));
        } else {
            recorder.store_supersede_selection(path, canonical);
        }
    }
}

fn note_read_as(path: &Path, bytes: &[u8], op: Op) {
    let Some(recorder) = active() else {
        return;
    };
    let key = fs::symlink_metadata(path)
        .ok()
        .map(|metadata| StatKey::of(&metadata))
        .unwrap_or_default();
    recorder.observe(
        path,
        op,
        Outcome::Read {
            sha256: sha256(bytes),
            key,
            racy: recorder.racy(&key),
        },
    );
}

/// Record the READ of `path` that a digest memo answered (integration-20,
/// INTEGRATION-20.md F4): crate::digest_memo's persistent table, an
/// in-process memo in front of it (repository_ctx's recorded-input
/// `FileDigestMemo`), or the bytes such a caller hashed from the file it
/// opened at `path`. `sha256` is that file's digest and `opened` its own
/// fstat — the exact stat the memo's lookup was keyed by (for a symlink the
/// target's) — which becomes the READ's key: never [`note_read`]'s fresh
/// lstat, since a hit reads nothing and a link's own lstat says nothing
/// about the bytes it leads to. As for a read through this facade
/// (`Recorder::key_before`), a symlink at `path` also becomes an LSTAT
/// observation (its target), so retargeting it is seen. Call it for every
/// answer, hit or read.
pub fn note_read_digest(path: &Path, opened: &fs::Metadata, sha256: [u8; 32]) {
    if let Some(recorder) = active() {
        recorder.read_digest(path, opened, sha256);
    }
}

/// Record an environment value the repository environment observed (ENV,
/// digest only; crate::repository_environment). The only ENV records: a
/// hit validates them against its own command's repository environment
/// (crate::snapshot::validate::Environment), so a value must come from
/// that map (the client environment with `--repo_env` applied), never from
/// the process environment directly.
pub fn note_env(name: &OsStr, value: Option<&OsStr>) {
    if let Some(recorder) = active() {
        recorder.observe_env(name, value);
    }
}

/// The digest [`note_env`] records for `value` (W6R: the repository
/// environment keeps it with its entry and records it at every lookup,
/// crate::repository_environment).
pub fn env_digest(value: Option<&OsStr>) -> Option<[u8; 32]> {
    value.map(|value| sha256(value.as_bytes()))
}

/// [`note_env`] of a value's [`env_digest`].
pub fn note_env_digest(name: &OsStr, digest: Option<[u8; 32]>) {
    if let Some(recorder) = active() {
        recorder.observe_env_digest(name, digest);
    }
}

/// Record a taint. `detail` is only formatted while recording.
pub fn taint(kind: Taint, detail: impl FnOnce() -> String) {
    if let Some(recorder) = active() {
        recorder.taint(kind, detail());
    }
}

/// The network taints of one non-local repository rule execution
/// (crate::repository_store's `ExecutedTaint`): its downloads only shaped
/// the tree it publishes, so a warm re-probe that reuses that publication
/// settles them with its `repository-rule-executed` taint; otherwise they
/// are recorded ([`NetworkSink::taint`]). Its non-blocking downloads carry
/// it to their worker threads ([`network_sink`], [`with_network_sink`]),
/// each holding a reference while it transfers.
#[derive(Debug, Default)]
pub struct NetworkSink(Mutex<Vec<String>>);

impl NetworkSink {
    /// Record the collected network taints.
    pub fn taint(&self) {
        for detail in std::mem::take(&mut *lock(&self.0)) {
            taint(Taint::Network, || detail);
        }
    }
}

thread_local! {
    static NETWORK_SINK: std::cell::RefCell<Option<Arc<NetworkSink>>> =
        const { std::cell::RefCell::new(None) };
}

/// A network access ([`Taint::Network`]): into the running repository rule
/// execution's [`NetworkSink`], if any, else recorded.
pub fn network_taint(detail: impl FnOnce() -> String) {
    if active().is_none() {
        return;
    }
    match NETWORK_SINK.with(|sink| sink.borrow().clone()) {
        Some(sink) => lock(&sink.0).push(detail()),
        None => taint(Taint::Network, detail),
    }
}

/// The [`NetworkSink`] of this thread's repository rule execution.
pub fn network_sink() -> Option<Arc<NetworkSink>> {
    NETWORK_SINK.with(|sink| sink.borrow().clone())
}

/// Run `work` with `sink` as this thread's [`NetworkSink`].
pub fn with_network_sink<R>(sink: Option<Arc<NetworkSink>>, work: impl FnOnce() -> R) -> R {
    let previous = NETWORK_SINK.with(|current| current.replace(sink));
    let result = work();
    NETWORK_SINK.with(|current| current.replace(previous));
    result
}

/// A provisional [`Taint::ExtensionEvaluated`]: a module extension evaluated
/// in this run whose result validated as the next run's reuse of its
/// lockfile entry would (crate::repository's extension re-probe). It taints
/// the run — every view of the taints lists it — until
/// [`confirm_provisional`] confirms that the entry stands in the lockfiles
/// as this command leaves them (crate::registry_session::RegistrySession::
/// note_hidden_lockfile, on every save path): fail-closed, a path that never
/// confirms keeps the taint.
pub fn provisional_taint(detail: impl FnOnce() -> String) {
    if let Some(recorder) = active() {
        recorder.provisional(detail());
    }
}

/// Confirm a [`provisional_taint`] (also after the window closed): it no
/// longer taints the run. A later replay of the same provisional event
/// (a captured set) taints again.
pub fn confirm_provisional(detail: &str) {
    wait_commits();
    if let Some(recorder) = active().or_else(|| RECORDER.get()) {
        lock(&recorder.provisional).remove(detail);
    }
}

/// Confirm the provisional network taints of `key` ([`HeldTaint::provisional`];
/// also after the window closed): they no longer taint the run. A later
/// replay of the same provisional event (a captured set) taints again.
pub fn confirm_network(key: &str) {
    wait_commits();
    if let Some(recorder) = active().or_else(|| RECORDER.get()) {
        lock(&recorder.provisional_network).remove(key);
    }
}

thread_local! {
    static REGISTRY_SINK: std::cell::RefCell<Option<Arc<NetworkSink>>> =
        const { std::cell::RefCell::new(None) };
}

/// A registry transfer's network access (crate::registry: registry files,
/// module source archives): into this thread's registry sink
/// ([`with_registry_sink`]), if any, else recorded. Never into a repository
/// rule's [`NetworkSink`].
pub fn registry_network_taint(detail: impl FnOnce() -> String) {
    if active().is_none() {
        return;
    }
    match REGISTRY_SINK.with(|sink| sink.borrow().clone()) {
        Some(sink) => lock(&sink.0).push(detail()),
        None => taint(Taint::Network, detail),
    }
}

/// Run `work` with `sink` as this thread's registry sink
/// ([`registry_network_taint`]).
pub fn with_registry_sink<R>(sink: Option<Arc<NetworkSink>>, work: impl FnOnce() -> R) -> R {
    let previous = REGISTRY_SINK.with(|current| current.replace(sink));
    let result = work();
    REGISTRY_SINK.with(|current| current.replace(previous));
    result
}

/// A taint (and the network taints of the work it covers, [`Self::sink`])
/// held until the work's outcome is known: recorded when dropped, or
/// settled ([`Self::settle`]) when the outcome is what the next run reads
/// without that work — a registry file whose bytes match the lockfile's
/// checksum (the next run reads them from the content-addressed cache),
/// a published registry tree the warm check reuses (crate::materializer).
pub struct HeldTaint {
    taint: Option<(Taint, String)>,
    network: Option<Arc<NetworkSink>>,
}

impl HeldTaint {
    /// Only the covered work's network taints.
    pub fn network() -> Self {
        Self {
            taint: None,
            network: active().map(|_| Arc::default()),
        }
    }

    /// `kind` (with `detail`, formatted only while recording) and the covered
    /// work's network taints.
    pub fn new(kind: Taint, detail: impl FnOnce() -> String) -> Self {
        let recording = active().is_some();
        Self {
            taint: recording.then(|| (kind, detail())),
            network: recording.then(Arc::default),
        }
    }

    /// The sink of the covered work's network taints ([`with_registry_sink`]).
    pub fn sink(&self) -> Option<Arc<NetworkSink>> {
        self.network.clone()
    }

    /// The covered work's network taints become provisional under `key`
    /// ([`confirm_network`] settles them; unconfirmed they taint the run
    /// like any taint): a registry file transfer whose bytes the lockfile
    /// this command writes will name by their checksum, so that the next
    /// command reads them from the content-addressed cache
    /// (crate::registry_session). The held taint (none for a transfer) is
    /// recorded; a transfer that still holds the sink records everything.
    pub fn provisional(mut self, key: impl FnOnce() -> String) {
        let Some(network) = self.network.take() else {
            return;
        };
        if Arc::strong_count(&network) > 1 {
            self.network = Some(network);
            return;
        }
        let details = std::mem::take(&mut *lock(&network.0));
        if details.is_empty() {
            return;
        }
        if let Some(recorder) = active() {
            recorder.provisional_network(key(), details);
        }
    }

    /// Nothing is recorded — unless a transfer still holds the sink (it is
    /// no part of the outcome): then everything is.
    pub fn settle(mut self) {
        if self
            .network
            .as_ref()
            .is_some_and(|network| Arc::strong_count(network) > 1)
        {
            return;
        }
        self.taint = None;
        self.network = None;
    }
}

impl Drop for HeldTaint {
    fn drop(&mut self) {
        if let Some((kind, detail)) = self.taint.take() {
            taint(kind, || detail);
        }
        if let Some(network) = self.network.take() {
            network.taint();
        }
    }
}

/// Record a taint even after the window closed (end-of-command conditions:
/// errors, a pending lockfile write).
pub fn taint_after_window(kind: Taint, detail: impl FnOnce() -> String) {
    if let Some(recorder) = RECORDER.get() {
        recorder.taint(kind, detail());
    }
}

/// The planned request decided the plan-dependent taints (L2-W4, PLAN-L2
/// update 1 §(c)4): what analysis registered (a build-info callback, a
/// `map_each` over a tree artifact — [`Taint::plan_dependent`]) moves to
/// [`Recording::plan_registered`], and only `blockers`, the plan's own
/// (crate::request::PlannedRequest::blockers: the actions the plan kept),
/// taint the run. Recorded also after the window closed.
pub fn settle_plan_taints(blockers: impl IntoIterator<Item = (Taint, String)>) {
    wait_commits();
    if let Some(recorder) = RECORDER.get() {
        recorder.settle_plan(blockers);
    }
}

/// While recording, brackets work that taints the run (see
/// [`MARKER_TAINTED_BEGIN`]) until the guard drops; nothing otherwise.
pub fn tainted_section() -> TaintedSection {
    let active = recording();
    if active {
        let _ = fs::symlink_metadata(MARKER_TAINTED_BEGIN);
    }
    TaintedSection(active)
}

/// The guard of [`tainted_section`].
pub struct TaintedSection(bool);

impl Drop for TaintedSection {
    fn drop(&mut self) {
        if self.0 {
            let _ = fs::symlink_metadata(MARKER_TAINTED_END);
        }
    }
}

/// Record a repository tree the run verified as a repository's root (REPO +
/// INTEGRITY): the lstat key of every entry below `root` (and of the
/// manifest), walked now. Call it after the tree's own verification (and
/// fingerprint refresh) succeeded; once per root and window (it replaces a
/// [`crossed_tree`] record of the same root).
pub fn repository_tree(kind: &'static str, name: &str, root: &Path, manifest: Option<&Path>) {
    // The tree's last use (docs/CACHE_GC.md).
    crate::cache_gc::note_tree_used(root);
    if let Some(recorder) = active() {
        recorder.claim_tree(Claim::Owner, kind, name, root, manifest);
    }
}

/// A producer verified during private proof. Unlike live reuse this never
/// updates GC last-use state. The caller must be inside `record_private` or a
/// discarded inspection scope; no public binding is implied by this claim.
pub(crate) fn proof_repository_tree(kind: &'static str, name: &str, root: &Path, manifest: &Path) {
    if let Some(recorder) = active() {
        recorder.claim_tree(Claim::Owner, kind, name, root, Some(manifest));
    }
}

/// A successful live selection. No path-based filtering or superseding is
/// performed: the pointer's READ remains an independent acceptance guard.
pub(crate) fn publication_selection(receipt: crate::repository_publication::Receipt) {
    if let Some(recorder) = active() {
        if recorder.redirected() {
            push_event(Event::Selection(receipt));
        } else {
            recorder.store_selection(receipt);
        }
    }
}

/// Record a published store tree a symlink crossed into before any
/// repository of the run claimed it (crate::source_links::StoreTrees), named
/// by its identity: [`repository_tree`] or [`local_tree`] replace it when
/// the repository is materialized later in the run; otherwise it stays in
/// [`Recording::crossed`] (a link into a tree no repository of the run has
/// as its root, e.g. an older publication).
pub fn crossed_tree(kind: &'static str, id: &str, root: &Path, manifest: &Path) {
    crate::cache_gc::note_tree_used(root);
    if let Some(recorder) = active() {
        recorder.claim_tree(Claim::Crossing, kind, id, root, Some(manifest));
    }
}

/// A local repository rule published (or kept) the tree at `root`: it is
/// replayed, never a REPO — a link that crossed into it earlier in the run
/// loses its record, so the recording is the same in either order.
pub fn local_tree(root: &Path) {
    crate::cache_gc::note_tree_used(root);
    if let Some(recorder) = active() {
        recorder.claim_tree(Claim::Local, "direct", "", root, None);
    }
}

// ---- text helpers ----------------------------------------------------------

pub fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// A path or name as one dump token: printable ASCII except `\` stays,
/// everything else (spaces, controls, non-ASCII and non-UTF-8 bytes) is
/// `\xNN`. Reversible (scripts/snapshot_fs_audit.py decodes it).
pub fn escape(text: &OsStr) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_graphic() && byte != b'\\' {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

fn escape_str(text: &str) -> String {
    escape(OsStr::new(text))
}

/// Write one diagnostics line (`bazel-rs-snapshot: ...`) to stderr. Snapshot
/// diagnostics appear in the record mode, under `BAZEL_RS_SNAPSHOT_EXPLAIN`,
/// for a verify mismatch and for an unknown `BAZEL_RS_SNAPSHOT` value (the
/// default `on` is otherwise silent); the prefix lets exact-stderr checks
/// drop them (like `PERF` lines).
pub fn diag(line: &str) {
    // The diagnostics stream: outside a stderr capture (crate::snapshot::diag).
    crate::snapshot::diag::line(&format!("bazel-rs-snapshot: {line}"));
}

/// Unit tests: a recording window of one thread.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// This thread's window, open until dropped.
    pub(crate) struct ThreadWindow {
        pub(crate) recorder: &'static Recorder,
    }

    /// Open a window of this thread only: what this thread observes goes
    /// to the returned recorder (frames included), nothing else changes
    /// for other threads.
    pub(crate) fn record_this_thread() -> ThreadWindow {
        let recorder: &'static Recorder = Box::leak(Box::new(Recorder::framed(now_ns())));
        THREAD_RECORDER.with(|cell| cell.set(Some(recorder)));
        ThreadWindow { recorder }
    }

    impl Drop for ThreadWindow {
        fn drop(&mut self) {
            THREAD_RECORDER.with(|cell| cell.set(None));
        }
    }

    /// Switch `hook` off on this thread until the guard drops (a kill
    /// switch: the test proves it needs the hook).
    pub(crate) fn hook_off(hook: Hook) -> HookOff {
        THREAD_HOOKS_OFF.with(|off| off.set(off.get() | hook.bit()));
        HookOff(hook)
    }

    pub(crate) struct HookOff(Hook);

    impl Drop for HookOff {
        fn drop(&mut self) {
            THREAD_HOOKS_OFF.with(|off| off.set(off.get() & !self.0.bit()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::record_this_thread;
    use super::*;

    /// Every save path of a process notes the hidden lockfile (the
    /// snapshot's save, the record report, a cquery graph's, a verify
    /// shadow): a repeat changes nothing, and another set of extensions is
    /// its own observation (no once-per-process gate drops it).
    #[test]
    fn hidden_lockfile_notes_repeat_without_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("MODULE.bazel.lock");
        fs::write(&path, b"{}").unwrap();
        let window = record_this_thread();
        let key = stat_key(&path);
        let ids = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        note_lockfile_entries(&path, ids(&["a"]), [1; 32], Some(key));
        note_lockfile_entries(&path, ids(&["a"]), [1; 32], Some(key));
        note_lockfile_entries(&path, ids(&["a", "b"]), [2; 32], None);
        note_lockfile_entries(&path, ids(&["a", "b"]), [2; 32], None);
        let recording = window.recorder.snapshot();
        let ops: Vec<&Op> = recording
            .observations
            .iter()
            .map(|(_, observation)| &observation.op)
            .collect();
        assert_eq!(
            ops,
            [
                &Op::LockfileEntries(ids(&["a"])),
                &Op::LockfileEntries(ids(&["a", "b"]))
            ]
        );
        assert!(recording.taints.is_empty(), "{:?}", recording.taints);
        // A pending write: always parsed (racy), whatever the key.
        assert!(
            recording
                .observations
                .iter()
                .any(|(_, observation)| matches!(
                    observation.outcome,
                    Outcome::Read { racy: true, .. }
                ))
        );
    }

    /// An extension evaluated while a repository rule executes taints the
    /// run with its downloads itself, never through the rule's sink
    /// (crate::repository wraps the evaluation in `with_network_sink(None)`).
    #[test]
    fn no_network_sink_records_downloads_as_taints() {
        let window = record_this_thread();
        let sink = Arc::new(NetworkSink::default());
        with_network_sink(Some(sink.clone()), || {
            network_taint(|| "in the rule".to_owned());
            with_network_sink(None, || network_taint(|| "in an extension".to_owned()));
        });
        assert_eq!(*lock(&sink.0), ["in the rule".to_owned()]);
        let taints = window.recorder.snapshot().taints;
        assert_eq!(
            taints
                .get(&Taint::Network)
                .map(|record| record.details.clone()),
            Some(vec!["in an extension".to_owned()])
        );
    }

    fn paths_of(recording: &Recording) -> Vec<(String, &'static str)> {
        recording
            .observations
            .iter()
            .map(|(path, observation)| (path.display().to_string(), observation.op.name()))
            .collect()
    }

    /// W6R: a load unit's frame reaches the recorder only through its
    /// commit; a dropped frame (an unused or aborted unit), and the
    /// `commit_to_recorder` applies a frame in the background, unless it
    /// holds an event whose effect depends on the commits' order (a taint,
    /// a claim, ...): that one at once, in the caller's order.
    #[test]
    fn background_commits_keep_order_dependent_events_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        let unit = unit_scope();
        taint(Taint::Network, || "one".to_owned());
        let observations = unit.finish();
        assert!(observations.0.order_dependent());
        commit_to_recorder(observations);
        assert!(lock(&window.recorder.taints).contains_key(&Taint::Network));
        let unit = unit_scope();
        exists(temp.path().join("g"));
        let observations = unit.finish();
        assert!(!observations.0.order_dependent());
        commit_to_recorder(observations);
        wait_commits();
        assert_eq!(
            paths_of(&window.recorder.snapshot()),
            [(temp.path().join("g").display().to_string(), "STAT")]
        );
        // A captured set holding a taint makes its replaying frame's
        // commit order-dependent until the set is recorded.
        let unit = unit_scope();
        let (_, captured) = capture(|| taint(Taint::Network, || "two".to_owned()));
        let observations = unit.finish();
        assert!(captured.is_some_and(|captured| captured.order_dependent));
        assert!(observations.0.order_dependent());
    }

    /// Discarded work's frame keeps its taints but its action
    /// registrations (done again, counted there).
    #[test]
    fn discarded_work_does_not_count_its_registrations() {
        let window = record_this_thread();
        let unit = unit_scope();
        taint(Taint::MapEach, || "//:a (x)".to_owned());
        taint(Taint::Network, || "fetch".to_owned());
        commit(unit.finish().without_registrations());
        let unit = unit_scope();
        taint(Taint::MapEach, || "//:a (x)".to_owned());
        commit(unit.finish());
        let taints = lock(&window.recorder.taints).clone();
        assert_eq!(taints[&Taint::MapEach].count, 1);
        assert_eq!(taints[&Taint::Network].count, 1);
    }

    /// Work done again ([`redone`]) after its first run's registrations
    /// were counted: what it observes is recorded, its registrations not.
    #[test]
    fn redone_work_does_not_count_its_registrations() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        taint(Taint::MapEach, || "//:a (x)".to_owned());
        let value = redone(|| {
            taint(Taint::MapEach, || "//:a (x)".to_owned());
            taint(Taint::Network, || "fetch".to_owned());
            exists(temp.path().join("r"));
            7
        });
        assert_eq!(value, 7);
        let taints = lock(&window.recorder.taints).clone();
        assert_eq!(taints[&Taint::MapEach].count, 1);
        assert_eq!(taints[&Taint::Network].count, 1);
        assert_eq!(
            paths_of(&window.recorder.snapshot()),
            [(temp.path().join("r").display().to_string(), "STAT")]
        );
    }

    /// captures inside it, record nothing.
    #[test]
    fn a_frame_reaches_the_recorder_only_through_its_commit() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("f");
        fs::write(&file, b"x").unwrap();
        let window = record_this_thread();
        let unit = unit_scope();
        read(&file).unwrap();
        let (_, captured) = capture(|| exists(temp.path().join("g")));
        assert!(captured.is_some());
        assert!(window.recorder.snapshot().observations.is_empty());
        let observations = unit.finish();
        assert!(window.recorder.snapshot().observations.is_empty());
        commit(observations);
        let file_text = file.display().to_string();
        let missing = temp.path().join("g").display().to_string();
        assert_eq!(
            paths_of(&window.recorder.snapshot()),
            [(file_text, "READ"), (missing.clone(), "STAT")]
        );
        // Dropped: nothing, captures included.
        let window = record_this_thread();
        {
            let _unit = unit_scope();
            read(&file).unwrap();
            let _ = capture(|| exists(temp.path().join("h")));
        }
        assert!(!in_frame());
        assert!(window.recorder.snapshot().observations.is_empty());
        // Outside every frame: at once.
        exists(temp.path().join("g"));
        assert_eq!(paths_of(&window.recorder.snapshot()), [(missing, "STAT")]);
    }

    /// The recorder is a set: an outcome a frame brings that conflicts
    /// with the recorded one makes the run Unstable at the commit, like
    /// two observations on one thread.
    #[test]
    fn a_conflicting_outcome_at_the_commit_is_unstable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("late");
        let window = record_this_thread();
        let unit = unit_scope();
        assert!(!exists(&path));
        let observations = unit.finish();
        fs::write(&path, b"now").unwrap();
        assert!(exists(&path));
        assert!(window.recorder.taints().is_empty());
        commit(observations);
        let taints = window.recorder.taints();
        assert_eq!(taints[&Taint::Unstable].count, 1, "{taints:?}");
        // The same outcome again: no conflict.
        let unit = unit_scope();
        assert!(exists(&path));
        commit(unit.finish());
        assert_eq!(window.recorder.taints()[&Taint::Unstable].count, 1);
    }

    /// A superseded path's earlier outcome is forgotten, in order: the
    /// replacement's outcome conflicts with nothing — directly and inside a
    /// frame (where the supersede applies at the commit, after the frame's
    /// earlier events) — while an outcome observed before the supersede but
    /// committed after it still conflicts (Unstable).
    #[test]
    fn a_superseded_outcome_is_forgotten_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pointer");
        let window = record_this_thread();
        fs::write(&path, b"old").unwrap();
        note_read(&path, b"old");
        fs::write(&path, b"new!").unwrap();
        supersede(&path);
        note_read(&path, b"new!");
        assert!(window.recorder.taints().is_empty());
        let unit = unit_scope();
        fs::write(&path, b"newer").unwrap();
        supersede(&path);
        note_read(&path, b"newer");
        commit(unit.finish());
        assert!(window.recorder.taints().is_empty());
        let recorded = window.recorder.snapshot();
        assert_eq!(recorded.observations.len(), 1, "{recorded:?}");
        // An outcome from a frame that saw the file before the supersede.
        let stale = unit_scope();
        note_read(&path, b"newer");
        let stale = stale.finish();
        fs::write(&path, b"newest").unwrap();
        supersede(&path);
        note_read(&path, b"newest");
        commit(stale);
        assert_eq!(window.recorder.taints()[&Taint::Unstable].count, 1);
    }

    /// Claims made inside frames merge to the recording the same claims
    /// make in any order outside them: the owner's record wins over a
    /// crossing's, whether the crossing came first or reached the recorder
    /// first.
    #[test]
    fn crossing_and_owner_claims_merge_alike_in_either_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("trees/abc");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("BUILD.bazel"), b"").unwrap();
        let manifest = temp.path().join("manifests/abc.json");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, b"{}").unwrap();
        let other = temp.path().join("trees/def");
        fs::create_dir_all(&other).unwrap();
        let other_manifest = temp.path().join("manifests/def.json");
        fs::write(&other_manifest, b"{}").unwrap();
        let shape = |recording: Recording| {
            (
                recording
                    .repositories
                    .iter()
                    .map(|record| (record.kind, record.name.clone(), record.entries.clone()))
                    .collect::<Vec<_>>(),
                recording.crossed,
            )
        };
        let owner = || repository_tree("direct", "abc", &root, Some(&manifest));
        let crossing = || {
            crossed_tree("direct", "abc", &root, &manifest);
            crossed_tree("direct", "def", &other, &other_manifest);
        };
        let reference = {
            let window = record_this_thread();
            owner();
            crossing();
            shape(window.recorder.snapshot())
        };
        assert_eq!(reference.0.len(), 2);
        assert_eq!(reference.1, std::slice::from_ref(&other));
        type Order = fn(&dyn Fn(), &dyn Fn());
        let orders: [Order; 4] = [
            // The crossing in a frame committed first, the owner after.
            |owner, crossing| {
                let unit = unit_scope();
                crossing();
                commit(unit.finish());
                owner();
            },
            // The owner first, a crossing's frame after.
            |owner, crossing| {
                owner();
                let unit = unit_scope();
                crossing();
                commit(unit.finish());
            },
            // Both in frames, the owner's committed last.
            |owner, crossing| {
                let first = unit_scope();
                crossing();
                let first = first.finish();
                let second = unit_scope();
                owner();
                let second = second.finish();
                commit(first);
                commit(second);
            },
            // The owner's frame committed first.
            |owner, crossing| {
                let first = unit_scope();
                owner();
                let first = first.finish();
                commit(first);
                let second = unit_scope();
                crossing();
                commit(second.finish());
            },
        ];
        for (index, order) in orders.iter().enumerate() {
            let window = record_this_thread();
            order(&owner, &crossing);
            assert_eq!(
                shape(window.recorder.snapshot()),
                reference,
                "order {index}"
            );
        }
    }

    #[test]
    fn publication_receipts_survive_detached_capture_without_erasing_reads() {
        use crate::repository_publication::{Origin, Receipt, Scope};
        let temp = tempfile::tempdir().unwrap();
        let pointer = temp.path().join("pointer");
        fs::write(&pointer, "owned selection bytes").unwrap();
        let receipt = Receipt {
            canonical: "+maker+r".into(),
            origin: Origin::DirectV2,
            spec: "a".repeat(64),
            publication: "b".repeat(64),
            scope: Scope::Shared,
            manifest_digest: [7; 32],
        };
        let window = record_this_thread();
        let (_, captured) = capture_detached(|| {
            read(&pointer).unwrap();
            publication_selection(receipt.clone());
        });
        assert!(window.recorder.snapshot().selections.is_empty());
        assert!(window.recorder.snapshot().observations.is_empty());
        let captured = captured.unwrap();
        let unit = unit_scope();
        replay(&captured);
        commit(unit.finish());
        replay(&captured);
        let recorded = window.recorder.snapshot();
        assert_eq!(recorded.selections, [receipt]);
        assert_eq!(recorded.observations.len(), 1);
        assert_eq!(recorded.observations[0].0, pointer);
        assert_eq!(recorded.observations[0].1.op, Op::Read);
        assert!(recorded.taints.is_empty());
        assert_eq!(window.recorder.take().selections, recorded.selections);
    }

    #[test]
    fn selection_reprobe_supersedes_only_its_own_operations() {
        let temp = tempfile::tempdir().unwrap();
        let pointer = temp.path().join("pointer");
        fs::write(&pointer, "old").unwrap();
        let window = record_this_thread();
        note_read(&pointer, b"old");
        note_selection_read(&pointer, b"old", "r");
        let unit = unit_scope();
        fs::write(&pointer, "new").unwrap();
        supersede_selection(&pointer, "r");
        note_selection_read(&pointer, b"new", "r");
        commit(unit.finish());
        let recording = window.recorder.snapshot();
        assert_eq!(recording.observations.len(), 2);
        assert!(recording.observations.iter().any(|(_, observation)| matches!(&observation.outcome,
            Outcome::Read { sha256: digest, .. } if observation.op == Op::Read && *digest == sha256(b"old"))));
        assert!(recording.observations.iter().any(|(_, observation)| matches!(&observation.outcome,
            Outcome::Read { sha256: digest, .. } if observation.op == Op::SelectionRead("r".into()) && *digest == sha256(b"new"))));
        assert!(recording.taints.is_empty());
    }

    /// A probe's absence of a pointer captured before this process
    /// published it, replayed after the publication's supersede (a captured
    /// set reaching the recorder later), is dropped like an earlier one; an
    /// absence of another repository's selection at that path stays.
    #[test]
    fn a_superseded_absence_replayed_later_is_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let pointer = temp.path().join("pointer");
        let window = record_this_thread();
        let (_, probe) = capture_detached(|| note_selection_absent(&pointer, "r"));
        let (_, other) = capture_detached(|| note_selection_absent(&pointer, "s"));
        fs::write(&pointer, "new").unwrap();
        supersede_selection(&pointer, "r");
        replay(probe.as_ref().unwrap());
        replay(other.as_ref().unwrap());
        let recording = window.recorder.snapshot();
        assert_eq!(
            recording.observations.len(),
            1,
            "{:?}",
            recording.observations
        );
        assert_eq!(
            recording.observations[0].1.op,
            Op::SelectionAbsent("s".into())
        );
    }

    #[test]
    fn private_probe_does_not_publish_incremental_repository_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private-runtime-input");
        let (_, recording) = record_private(|| note_repository_input(&path, true));
        assert!(recording.observations.is_empty());
        assert!(
            !repository_inputs()
                .iter()
                .any(|(input, _, _)| input == &path)
        );
    }

    /// A captured set lands in the recorder at most once, however many
    /// frames hold it and in whatever order they commit (a taint inside it
    /// counts once, as on one thread); replays into frames stay there.
    #[test]
    fn a_captured_set_replays_once_per_sink() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        let first = unit_scope();
        let (_, captured) = capture(|| {
            exists(temp.path().join("a"));
            taint(Taint::CrossRepositorySymlink, || "inside".to_owned());
        });
        let captured = captured.unwrap();
        let first = first.finish();
        let second = unit_scope();
        replay(&captured);
        replay(&captured);
        let second = second.finish();
        assert_eq!(second.0.children.len(), 1);
        assert!(window.recorder.snapshot().observations.is_empty());
        commit(second);
        commit(first);
        replay(&captured);
        let recording = window.recorder.snapshot();
        assert_eq!(recording.observations.len(), 1);
        assert_eq!(
            recording.taints[&Taint::CrossRepositorySymlink].count,
            1,
            "{:?}",
            recording.taints
        );
        // Joined sets replay their parts once too.
        let window = record_this_thread();
        let unit = unit_scope();
        let (_, one) = capture(|| exists(temp.path().join("one")));
        let (_, two) = capture(|| exists(temp.path().join("two")));
        drop(unit);
        let joined = Captured::join(one.clone(), two).unwrap();
        replay(&joined);
        replay(one.as_ref().unwrap());
        assert_eq!(window.recorder.snapshot().observations.len(), 2);
    }

    /// A detached capture (a warm-reuse probe) hands nothing to the frame
    /// around it: what it observed reaches the recorder only where its
    /// set is replayed.
    #[test]
    fn detached_captures_do_not_forward() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        let unit = unit_scope();
        exists(temp.path().join("unit"));
        let (_, detached) = capture_detached(|| {
            exists(temp.path().join("probe"));
            // An attached capture inside it goes to the detached set.
            let _ = capture(|| exists(temp.path().join("nested")));
        });
        let detached = detached.unwrap();
        commit(unit.finish());
        let unit_path = temp.path().join("unit").display().to_string();
        assert_eq!(
            paths_of(&window.recorder.snapshot()),
            [(unit_path.clone(), "STAT")]
        );
        replay(&detached);
        let mut seen: Vec<String> = paths_of(&window.recorder.snapshot())
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        seen.sort();
        let mut expected: Vec<String> = ["nested", "probe", "unit"]
            .iter()
            .map(|name| temp.path().join(name).display().to_string())
            .collect();
        expected.sort();
        assert_eq!(seen, expected);
        // A discard frame drops everything, its captures' forwarding too.
        let window = record_this_thread();
        let kept = discard(|| {
            exists(temp.path().join("hint"));
            capture(|| exists(temp.path().join("memo"))).1
        });
        assert!(window.recorder.snapshot().observations.is_empty());
        replay(kept.as_ref().unwrap());
        assert_eq!(window.recorder.snapshot().observations.len(), 1);
    }

    /// Outside frames (the evaluator's linearization and walks inside a
    /// running attempt): what is observed and committed reaches the
    /// recorder at once, frames opened inside work as usual, and the
    /// enclosing frames are back afterwards, also after a panic; dropping
    /// them then loses nothing of it.
    #[test]
    fn outside_frames_records_into_the_recorder() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        let attempt = unit_scope();
        let (_, captured) = capture(|| {
            outside_frames(|| {
                assert!(!in_frame());
                exists(temp.path().join("walked"));
                let inner = unit_scope();
                exists(temp.path().join("merged"));
                commit(inner.finish());
                discard(|| exists(temp.path().join("dropped")));
            })
        });
        assert!(captured.is_none(), "nothing went to the enclosing frames");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            outside_frames(|| {
                let _open = unit_scope();
                exists(temp.path().join("before panic"));
                panic!("a walk's panic");
            })
        }));
        assert!(panicked.is_err());
        assert!(in_frame());
        exists(temp.path().join("framed"));
        // The attempt abandoned: its frame dropped.
        drop(attempt);
        assert!(!in_frame());
        let mut seen: Vec<String> = paths_of(&window.recorder.snapshot())
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        seen.sort();
        let mut expected: Vec<String> = ["merged", "walked"]
            .iter()
            .map(|name| temp.path().join(name).display().to_string())
            .collect();
        expected.sort();
        assert_eq!(seen, expected);
    }

    /// `outside_frames`' invariant: a frame opened before the call and
    /// finished inside it is caught in debug builds.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "closed inside it")]
    fn a_frame_from_outside_closed_inside_outside_frames_is_an_error() {
        let _window = record_this_thread();
        let unit = unit_scope();
        outside_frames(move || drop(unit.finish()));
    }

    /// A private proof ([`record_private`]) copies the captured sets it
    /// replays (a memo hit inside the proof) without consuming them: the
    /// window still records a set when the frame holding it commits after
    /// the proof. A set the window recorded already (its events freed)
    /// taints the proof instead of proving with fewer inputs.
    #[test]
    fn private_proofs_do_not_consume_the_windows_captured_sets() {
        let temp = tempfile::tempdir().unwrap();
        let window = record_this_thread();
        let unit = unit_scope();
        let (_, memo) = capture(|| exists(temp.path().join("memo")));
        let memo = memo.unwrap();
        let (_, proof) = record_private(|| replay(&memo));
        assert_eq!(proof.observations.len(), 1, "{:?}", proof.observations);
        assert!(proof.taints.is_empty());
        assert!(!memo.is_recorded());
        commit(unit.finish());
        assert!(memo.is_recorded());
        let memo_path = temp.path().join("memo").display().to_string();
        assert_eq!(paths_of(&window.recorder.snapshot()), [(memo_path, "STAT")]);
        if !auditing() {
            let (_, late) = record_private(|| replay(&memo));
            assert!(late.taints.contains_key(&Taint::Unstable), "{late:?}");
        }
    }

    /// Two spellings of one path (`Path` equality ignores a trailing
    /// separator) share one entry with the smallest spelling, in either
    /// order, so the recording does not depend on which came first.
    #[test]
    fn a_path_spelled_two_ways_keeps_its_smallest_spelling_in_any_order() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("d");
        fs::create_dir(&dir).unwrap();
        let slashed = PathBuf::from(format!("{}/", dir.display()));
        assert_eq!(dir, slashed);
        for order in [[&dir, &slashed], [&slashed, &dir]] {
            let recorder = Recorder::new(now_ns());
            for path in order {
                recorder.observe(path, Op::Stat, Outcome::Kind(FileKind::Dir));
                recorder.observe(path, Op::Canon, Outcome::Path(dir.clone()));
            }
            for recording in [recorder.snapshot(), recorder.take()] {
                assert_eq!(recording.observations.len(), 2);
                for (path, _) in &recording.observations {
                    assert_eq!(path.as_os_str(), dir.as_os_str());
                }
            }
        }
    }

    /// Outside a window every frame operation is inert: nothing is
    /// captured, committed or replayed, and no frame stays open.
    #[test]
    fn frames_are_inert_when_not_recording() {
        let temp = tempfile::tempdir().unwrap();
        let unit = unit_scope();
        exists(temp.path().join("a"));
        let (_, captured) = capture(|| exists(temp.path().join("b")));
        let (_, detached) = capture_detached(|| exists(temp.path().join("c")));
        discard(|| exists(temp.path().join("d")));
        assert!(captured.is_none() && detached.is_none());
        assert!(!in_frame());
        let observations = unit.finish();
        assert!(observations.is_empty());
        commit(observations);
        assert!(!in_frame());
    }

    #[test]
    fn invalid_utf8_error_matches_std() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bad");
        fs::write(&path, [0xff, 0xfe]).unwrap();
        let std_error = fs::read_to_string(&path).unwrap_err();
        let recorder = Recorder::new(now_ns());
        let bytes = recorder.read(&path).unwrap();
        let ours = String::from_utf8(bytes)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                )
            })
            .unwrap_err();
        assert_eq!(ours.kind(), std_error.kind());
        assert_eq!(ours.to_string(), std_error.to_string());
    }

    #[test]
    fn recorder_reads_like_std_and_records_outcomes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a"), b"alpha").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/f.go"), b"x").unwrap();
        fs::create_dir(root.join("dir/sub")).unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        let recorder = Recorder::new(now_ns());
        assert_eq!(recorder.read(&root.join("a")).unwrap(), b"alpha");
        assert_eq!(recorder.read(&root.join("link")).unwrap(), b"alpha");
        let missing = recorder.read(&root.join("missing")).unwrap_err();
        assert_eq!(
            missing.to_string(),
            fs::read(root.join("missing")).unwrap_err().to_string()
        );
        let listed = recorder
            .read_dir_projected(&root.join("dir"), &Projection::Directories)
            .unwrap();
        let names: Vec<_> = listed
            .into_iter()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![OsString::from("sub")]);
        let recording = recorder.snapshot();
        let ops: Vec<(String, String)> = recording
            .observations
            .iter()
            .map(|(path, observation)| {
                (
                    path.strip_prefix(root).unwrap().display().to_string(),
                    observation.op.name().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            ops,
            [
                ("a", "READ"),
                ("dir", "READDIR"),
                ("link", "READ"),
                ("link", "LSTAT"),
                ("missing", "READ"),
            ]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
        );
        // Freshly written files are racy.
        assert!(matches!(
            recording.observations[0].1.outcome,
            Outcome::Read { racy: true, .. }
        ));
        assert!(recording.taints.is_empty(), "{:?}", recording.taints);
    }

    /// A digest memo's answer (integration-20 F4) is recorded as the READ a
    /// read through the facade records: the opened file's stat — for a
    /// symlink the target's, plus the link's LSTAT — never the link's own
    /// lstat.
    #[test]
    fn digest_memo_answers_are_reads_keyed_by_the_opened_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a"), b"alpha").unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        let digest = sha256(b"alpha");
        let opened = fs::File::open(root.join("link"))
            .unwrap()
            .metadata()
            .unwrap();
        let memo = Recorder::new(now_ns());
        memo.read_digest(
            &root.join("a"),
            &fs::metadata(root.join("a")).unwrap(),
            digest,
        );
        memo.read_digest(&root.join("link"), &opened, digest);
        let facade = Recorder::new(now_ns());
        facade.read(&root.join("a")).unwrap();
        facade.read(&root.join("link")).unwrap();
        let (memo, facade) = (memo.snapshot(), facade.snapshot());
        assert_eq!(memo.observations, facade.observations);
        let key = StatKey::of(&opened);
        assert_ne!(
            key,
            StatKey::of(&fs::symlink_metadata(root.join("link")).unwrap())
        );
        let link_read = memo
            .observations
            .iter()
            .find(|(path, observation)| path.ends_with("link") && observation.op == Op::Read)
            .unwrap();
        assert!(matches!(
            link_read.1.outcome,
            Outcome::Read { sha256, key: read_key, .. } if sha256 == digest && read_key == key
        ));
        assert!(memo.observations.iter().any(|(path, observation)| {
            path.ends_with("link")
                && observation.op == Op::Lstat
                && observation.outcome == Outcome::Link(PathBuf::from("a"))
        }));
        assert!(memo.taints.is_empty(), "{:?}", memo.taints);
    }

    #[test]
    fn conflicting_outcomes_are_unstable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("f");
        let recorder = Recorder::new(now_ns());
        recorder.observe(&path, Op::Stat, Outcome::Error(2));
        recorder.observe(&path, Op::Stat, Outcome::Error(2));
        assert!(recorder.snapshot().taints.is_empty());
        recorder.observe(&path, Op::Stat, Outcome::Kind(FileKind::File));
        let taints = recorder.snapshot().taints;
        assert_eq!(taints[&Taint::Unstable].count, 1);
    }

    /// Two verifications of one publication race (workers' warm probes):
    /// the later one's fingerprint refresh rewrites the manifest after the
    /// first claim walked it. The record keeps the manifest's latest key.
    #[test]
    fn a_later_owner_claim_records_the_refreshed_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("trees/abc");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("BUILD.bazel"), b"").unwrap();
        let manifest = temp.path().join("manifests/abc.json");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, b"{\"v\": 1}").unwrap();
        let recorder = Recorder::new(now_ns());
        let manifest_key = |recording: &Recording| {
            recording.repositories[0]
                .entries
                .iter()
                .find(|entry| entry.path == manifest)
                .map(|entry| entry.state)
                .unwrap()
        };
        recorder.claim_tree(Claim::Owner, "direct", "abc", &root, Some(&manifest));
        let first = manifest_key(&recorder.snapshot());
        // The refresh: a new file renamed over the manifest (a new inode).
        let staged = temp.path().join("manifests/.staged");
        fs::write(&staged, b"{\"v\": 2}").unwrap();
        fs::rename(&staged, &manifest).unwrap();
        recorder.claim_tree(Claim::Owner, "direct", "abc", &root, Some(&manifest));
        let recording = recorder.snapshot();
        assert_eq!(recording.repositories.len(), 1);
        let second = manifest_key(&recording);
        assert_ne!(first, second);
        let now = fs::symlink_metadata(&manifest).unwrap();
        assert_eq!(second, Ok((FileKind::File, StatKey::of(&now))));
        // The tree's entries were walked once; the root entry is unchanged.
        assert!(
            recording.repositories[0]
                .entries
                .iter()
                .any(|entry| entry.path == root.join("BUILD.bazel"))
        );
    }

    #[test]
    fn racy_rule_uses_the_later_of_mtime_and_ctime() {
        let key = StatKey {
            mtime_ns: 10 * 1_000_000_000,
            ctime_ns: 20 * 1_000_000_000,
            ..StatKey::default()
        };
        assert!(key.racy(21 * 1_000_000_000));
        assert!(!key.racy(22 * 1_000_000_000));
        assert!(key.racy(5 * 1_000_000_000), "future-dated is racy");
    }

    #[test]
    fn escape_is_reversible_text() {
        assert_eq!(escape(OsStr::new("a b\\c")), "a\\x20b\\x5cc");
        assert_eq!(
            escape(OsStr::from_bytes(&[b'x', 0xff])),
            "x\\xff".to_owned()
        );
    }
}
