//! Snapshot validation (PLAN-L2 §1c): decide, by reading only, whether every
//! input planning observed is unchanged. W3 runs it as a timed dry run over
//! the in-memory recording (crate::snapshot::record); W5 will run the same
//! checks over a stored snapshot's INPUTS section before a hit.
//!
//! Per observation, on `min(available_parallelism, 16)` scoped threads over
//! the path-sorted list (contiguous blocks keep directory locality):
//!
//! * STAT / LSTAT: the type class is unchanged; a symlink's target too.
//! * READ: lstat (a symlink: its target's stat) must be a regular file; an
//!   unchanged stat key outside the racy window is trusted, else the file is
//!   re-read (its fstat must equal the lstat, or the check fails as
//!   Unstable) and the SHA-256 compared — a match with a now-settled key is
//!   counted as refreshable.
//! * READDIR: the same pattern over the directory's stat key and the
//!   projected listing digest.
//! * CANON / READLINK: the resulting path is unchanged.
//! * ENV: the digest of the value in this command's repository environment
//!   ([`Environment`]: the client environment with `--repo_env` applied,
//!   the very map the full analysis reads; L2-W5f review F1).
//! * INTEGRITY: the lstat key of every verified repository entry; a changed
//!   or racy entry sends its repository to the existing tree verification
//!   (counted here, not run).
//!
//! A dry run never stops early: it counts every mismatch, so the report
//! shows the full cost of a hit's validation and every stale input.
//!
//! Policy (PLAN-L2 update 1, decision (1)): by default a hit validates per
//! tree ([`Policy::PerTree`]: the observations outside verified repository
//! trees and those at or below a symlink of a tree, plus each tree's root,
//! manifest and directories — a content-addressed tree whose root, manifest
//! and directories are unchanged stands for everything inside it, like
//! Bazel trusting repository markers: any file added, deleted or renamed in
//! it changes a directory's key, a miss (L2-W5f review F3), and only an
//! in-place edit of a file's bytes goes unseen until execution hashes the
//! file by its change time (crate::digest_memo; the documented deviation).
//! A tree does not stand for what its links reach: the glob walker and
//! the BUILD lookups record a host directory listed through a tree's link
//! under the logical path inside the tree); the existing
//! `--verify_repo_tampering` / `BAZEL_RS_VERIFY_REPOS=full` switch selects
//! every INTEGRITY entry too ([`Policy::Full`]). Below
//! [`SINGLE_THREAD_CHECKS`] checks one thread runs them (thread start-up
//! dominates otherwise).

use crate::observed_fs::{
    FileKind, IntegrityEntry, Observation, Op, Outcome, Recording, RepositoryRecord, StatKey,
    escape, listing_digest,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BLOCK: usize = 256;
const EXAMPLES: usize = 20;

/// The repository environment a recording's ENV observations are checked
/// against: the client environment with `--repo_env` applied, in order
/// (crate::repo_env::repository_environment) — exactly the map the full
/// analysis's repository environment answers from
/// (crate::repository_environment::FixedReader, the only source of ENV
/// records, crate::observed_fs::note_env). Never the process environment:
/// an option may set, remove or re-inherit a name, and the last entry wins
/// (`--repo_env=X=v --repo_env=X` follows the client's `X` again; L2-W5f
/// review F1, a reproduced false hit when such names were skipped as
/// "fixed").
#[derive(Clone, Debug, Default)]
pub struct Environment<'a>(BTreeMap<&'a OsStr, &'a OsStr>);

impl<'a> Environment<'a> {
    /// The map of `entries` (name, value); a later duplicate name wins.
    pub fn new(entries: &'a [(OsString, OsString)]) -> Self {
        Self(
            entries
                .iter()
                .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
                .collect(),
        )
    }

    /// The SHA-256 of `name`'s value (`None`: unset), as recorded.
    fn digest(&self, name: &OsStr) -> Option<[u8; 32]> {
        self.0
            .get(name)
            .map(|value| -> [u8; 32] { Sha256::digest(value.as_bytes()).into() })
    }
}

/// What a dry run found and how long it took.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub elapsed: Duration,
    pub threads: usize,
    /// Filesystem observations checked.
    pub observations: usize,
    /// READ / READDIR observations trusted by an unchanged, settled stat key.
    pub trusted_by_stat: usize,
    /// READ / READDIR observations re-read and compared by content (racy or
    /// changed key).
    pub content_checks: usize,
    /// Content checks that matched with a key settled now (a store would
    /// refresh the key).
    pub refreshable: usize,
    /// Environment variables checked.
    pub env: usize,
    /// Integrity entries checked.
    pub integrity: usize,
    /// Repositories whose tree verification a hit would have to run (a
    /// changed or racy integrity entry).
    pub repositories_to_verify: usize,
    pub mismatches: usize,
    /// The first mismatches, in path order per thread block.
    pub examples: Vec<String>,
    /// The first observations that needed a content check.
    pub content_checked: Vec<String>,
    /// Thread time spent on filesystem observations and on integrity
    /// entries (summed over the threads).
    pub observation_time: Duration,
    pub integrity_time: Duration,
    /// Wall time of the phases: building the work list, the filesystem
    /// checks (all threads), the environment checks.
    pub setup_time: Duration,
    pub checks_time: Duration,
    pub env_time: Duration,
}

#[derive(Default)]
struct Tally {
    observations: usize,
    trusted_by_stat: usize,
    content_checks: usize,
    refreshable: usize,
    integrity: usize,
    mismatches: usize,
    examples: Vec<String>,
    content_checked: Vec<String>,
    observation_time: Duration,
    integrity_time: Duration,
}

impl Tally {
    fn mismatch(&mut self, text: String) {
        self.mismatches += 1;
        if self.examples.len() < EXAMPLES {
            self.examples.push(text);
        }
    }
}

enum Checked {
    /// A type, path or errno compare.
    Plain,
    /// Trusted by an unchanged, settled stat key.
    Stat,
    /// Re-read and compared; `refresh`: the key is settled now (`key`, the
    /// key a store refreshes the observation to).
    Content { refresh: bool, key: StatKey },
}

enum Work<'a> {
    Observation(&'a Path, &'a Observation),
    Integrity(usize, &'a IntegrityEntry),
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX)
        })
}

fn errno(error: &io::Error) -> i32 {
    error.raw_os_error().unwrap_or(-1)
}

fn same(path: &Path, op: &Op, expected: &Outcome, got: Outcome) -> Result<Checked, String> {
    if *expected == got {
        Ok(Checked::Plain)
    } else {
        Err(format!(
            "{} {}: recorded {expected}, now {got}",
            op.name(),
            escape(path.as_os_str())
        ))
    }
}

/// lstat, or a symlink's followed stat (the READ key rule of
/// crate::observed_fs).
fn read_key_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        fs::metadata(path)
    } else {
        Ok(metadata)
    }
}

fn check(path: &Path, observation: &Observation) -> Result<Checked, String> {
    let op = &observation.op;
    let shown = || escape(path.as_os_str());
    match (op, &observation.outcome) {
        (Op::Stat, expected) => {
            let got = match fs::metadata(path) {
                Ok(metadata) => Outcome::Kind(FileKind::of(metadata.file_type())),
                Err(error) => Outcome::Error(errno(&error)),
            };
            same(path, op, expected, got)
        }
        (Op::Lstat | Op::SelectionAbsent(_), expected) => {
            let got = match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => match fs::read_link(path) {
                    Ok(target) => Outcome::Link(target),
                    Err(error) => Outcome::Error(errno(&error)),
                },
                Ok(metadata) => Outcome::Kind(FileKind::of(metadata.file_type())),
                Err(error) => Outcome::Error(errno(&error)),
            };
            same(path, op, expected, got)
        }
        (Op::Canon, expected) => {
            let got = match fs::canonicalize(path) {
                Ok(resolved) => Outcome::Path(resolved),
                Err(error) => Outcome::Error(errno(&error)),
            };
            same(path, op, expected, got)
        }
        (Op::ReadLink, expected) => {
            let got = match fs::read_link(path) {
                Ok(target) => Outcome::Path(target),
                Err(error) => Outcome::Error(errno(&error)),
            };
            same(path, op, expected, got)
        }
        (Op::LockfileEntries(ids), Outcome::Read { sha256, key, racy }) => {
            // The hidden lockfile as its reader takes it: absent or
            // unreadable is empty (crate::registry_session).
            let stat = || {
                fs::symlink_metadata(path)
                    .ok()
                    .map(|metadata| StatKey::of(&metadata))
                    .unwrap_or_default()
            };
            let current = stat();
            if !racy && current == *key {
                return Ok(Checked::Stat);
            }
            let start = now_ns();
            let lockfile = fs::read(path)
                .ok()
                .and_then(|bytes| {
                    crate::lockfile::Lockfile::parse(
                        &String::from_utf8_lossy(&bytes),
                        crate::lockfile::LockfileMode::Update,
                    )
                    .ok()
                })
                .unwrap_or_default();
            if stat() != current {
                return Err(format!(
                    "LOCKFILE_ENTRIES {}: changed while validated (Unstable)",
                    shown()
                ));
            }
            let ids: BTreeSet<String> = ids.iter().cloned().collect();
            if lockfile.entries_digest(&ids) != *sha256 {
                return Err(format!(
                    "LOCKFILE_ENTRIES {}: the entries of {} module extension(s) changed",
                    shown(),
                    ids.len()
                ));
            }
            Ok(Checked::Content {
                refresh: !current.racy(start),
                key: current,
            })
        }
        (Op::LockfileEntries(_), _) => Err(format!(
            "LOCKFILE_ENTRIES {}: not a recorded digest",
            shown()
        )),
        (Op::Read | Op::SelectionRead(_), Outcome::Error(code)) => match fs::read(path) {
            Err(error) if errno(&error) == *code => Ok(Checked::Plain),
            Err(error) => Err(format!(
                "READ {}: recorded error:{code}, now {error}",
                shown()
            )),
            Ok(_) => Err(format!(
                "READ {}: recorded error:{code}, now readable",
                shown()
            )),
        },
        (Op::Read | Op::SelectionRead(_), Outcome::Read { sha256, key, racy }) => {
            let metadata =
                read_key_metadata(path).map_err(|error| format!("READ {}: {error}", shown()))?;
            if !metadata.is_file() {
                return Err(format!("READ {}: no longer a regular file", shown()));
            }
            let current = StatKey::of(&metadata);
            if !racy && current == *key {
                return Ok(Checked::Stat);
            }
            let start = now_ns();
            let mut file =
                fs::File::open(path).map_err(|error| format!("READ {}: {error}", shown()))?;
            let mut digest = Sha256::new();
            io::copy(&mut file, &mut digest)
                .map_err(|error| format!("READ {}: {error}", shown()))?;
            let after = file
                .metadata()
                .map_err(|error| format!("READ {}: {error}", shown()))?;
            if StatKey::of(&after) != current {
                return Err(format!(
                    "READ {}: changed while validated (Unstable)",
                    shown()
                ));
            }
            let actual: [u8; 32] = digest.finalize().into();
            if actual != *sha256 {
                return Err(format!("READ {}: content changed", shown()));
            }
            Ok(Checked::Content {
                refresh: !current.racy(start),
                key: current,
            })
        }
        (Op::ReadDir(_), Outcome::Error(code)) => match fs::read_dir(path) {
            Err(error) if errno(&error) == *code => Ok(Checked::Plain),
            Err(error) => Err(format!(
                "READDIR {}: recorded error:{code}, now {error}",
                shown()
            )),
            Ok(entries) => match entries.collect::<Result<Vec<_>, _>>() {
                Err(error) if errno(&error) == *code => Ok(Checked::Plain),
                _ => Err(format!(
                    "READDIR {}: recorded error:{code}, now listable",
                    shown()
                )),
            },
        },
        (
            Op::ReadDir(projection),
            Outcome::Listing {
                digest, key, racy, ..
            },
        ) => {
            let metadata =
                fs::metadata(path).map_err(|error| format!("READDIR {}: {error}", shown()))?;
            let current = StatKey::of(&metadata);
            if !racy && current == *key {
                return Ok(Checked::Stat);
            }
            let start = now_ns();
            let compiled = projection.compile();
            let mut entries = Vec::new();
            for entry in
                fs::read_dir(path).map_err(|error| format!("READDIR {}: {error}", shown()))?
            {
                let entry = entry.map_err(|error| format!("READDIR {}: {error}", shown()))?;
                let name = entry.file_name();
                let kind = entry.file_type().ok().map(FileKind::of);
                if compiled.digests(path, &name, kind) {
                    entries.push((name, kind.map_or(b'e', FileKind::letter)));
                }
            }
            let after =
                fs::metadata(path).map_err(|error| format!("READDIR {}: {error}", shown()))?;
            if StatKey::of(&after) != current {
                return Err(format!(
                    "READDIR {}: changed while validated (Unstable)",
                    shown()
                ));
            }
            if listing_digest(&mut entries) != *digest {
                return Err(format!(
                    "READDIR[{projection}] {}: listing changed",
                    shown()
                ));
            }
            Ok(Checked::Content {
                refresh: !current.racy(start),
                key: current,
            })
        }
        (op, outcome) => Err(format!(
            "{} {}: malformed record {outcome}",
            op.name(),
            shown()
        )),
    }
}

fn check_integrity(entry: &IntegrityEntry) -> Result<(), String> {
    let got = match fs::symlink_metadata(&entry.path) {
        Ok(metadata) => Ok((FileKind::of(metadata.file_type()), StatKey::of(&metadata))),
        Err(error) => Err(errno(&error)),
    };
    if got != entry.state {
        return Err(format!(
            "INTEGRITY {}: lstat changed",
            escape(entry.path.as_os_str())
        ));
    }
    if entry.racy {
        return Err(format!(
            "INTEGRITY {}: racy entry (needs the tree verification)",
            escape(entry.path.as_os_str())
        ));
    }
    Ok(())
}

/// The roots of the verified repository trees, sorted.
fn verified_roots(recording: &Recording) -> Vec<&Path> {
    let mut roots: Vec<&Path> = recording
        .repositories
        .iter()
        .map(|repository| repository.root.as_path())
        .collect();
    roots.sort();
    roots
}

/// The symlinks of the verified repository trees (their INTEGRITY entries
/// of kind symlink below the root, or a root that is a link), sorted. The
/// integrity walk never descends into a link, so no two of them nest (as
/// the trees themselves do not).
fn tree_links(recording: &Recording) -> Vec<&Path> {
    let mut links: Vec<&Path> = recording
        .repositories
        .iter()
        .flat_map(|repository| {
            repository.entries.iter().filter(|entry| {
                matches!(entry.state, Ok((FileKind::Symlink, _)))
                    && entry.path.starts_with(&repository.root)
            })
        })
        .map(|entry| entry.path.as_path())
        .collect();
    links.sort();
    links
}

/// Whether `path` lies inside (or is) one of the sorted, non-nested `roots`.
fn inside(roots: &[&Path], path: &Path) -> bool {
    let at = roots.partition_point(|root| *root <= path);
    at > 0 && path.starts_with(roots[at - 1])
}

/// How many observations lie inside verified repository trees, and how many
/// of those at or below a symlink of their tree (which the per-tree policy
/// validates too).
pub fn observations_inside_verified_trees(recording: &Recording) -> (usize, usize) {
    let roots = verified_roots(recording);
    let links = tree_links(recording);
    let mut counts = (0, 0);
    for (path, _) in &recording.observations {
        if inside(&roots, path) {
            counts.0 += 1;
            counts.1 += usize::from(inside(&links, path));
        }
    }
    counts
}

/// The recording a per-tree summary policy would validate (PLAN-L2 §7 "when
/// to escalate": repository tree checks above 20 ms on a hit): the
/// observations outside the verified repository trees — a content-addressed
/// tree whose root, manifest and directories are unchanged stands for
/// everything recorded inside it — and those at or below a symlink of a
/// verified tree: the tree fixes the link, not what it reaches (the glob
/// walker lists a host directory through a link, and `glob::is_subpackage`
/// stats its BUILD files, under the logical path inside the tree; a header
/// added to that host directory must be a miss) — plus per tree only the
/// root, manifest and directory integrity entries ([`is_per_tree_entry`]).
pub fn per_tree_summary(recording: &Recording) -> Recording {
    let roots = verified_roots(recording);
    let links = tree_links(recording);
    let observations = recording
        .observations
        .iter()
        .filter(|(path, _)| !inside(&roots, path) || inside(&links, path))
        .cloned()
        .collect();
    let repositories = recording
        .repositories
        .iter()
        .map(|repository| RepositoryRecord {
            kind: repository.kind,
            name: repository.name.clone(),
            root: repository.root.clone(),
            manifest: repository.manifest.clone(),
            entries: repository
                .entries
                .iter()
                .filter(|entry| is_per_tree_entry(repository, entry))
                .cloned()
                .collect(),
        })
        .collect();
    Recording {
        window_start_ns: recording.window_start_ns,
        window: recording.window,
        observations,
        env: recording.env.clone(),
        selections: recording.selections.clone(),
        repositories,
        crossed: recording.crossed.clone(),
        taints: recording.taints.clone(),
        plan_registered: recording.plan_registered.clone(),
    }
}

/// What the per-tree policy validates of a tree: its root, its manifest and
/// every directory below the root (L2-W5f review F3). A file added,
/// deleted or renamed anywhere in the tree changes its directory's lstat
/// key (mtime and ctime), so such damage is a miss — the full analysis
/// repairs the tree — instead of a hit that executes with a damaged tree;
/// an in-place edit of a file's bytes keeps every directory key (the
/// documented deviation: execution hashes the file by its change time).
fn is_per_tree_entry(repository: &RepositoryRecord, entry: &IntegrityEntry) -> bool {
    entry.path == repository.root
        || repository
            .manifest
            .as_ref()
            .is_some_and(|manifest| entry.path == *manifest)
        || matches!(entry.state, Ok((FileKind::Dir, _)))
}

/// Path order on raw bytes with `/` before every other byte: the order of
/// `Path::cmp` for normalized absolute paths, without parsing components
/// (a large recording's selection compares paths a few hundred thousand
/// times).
pub(crate) fn path_order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let key = |byte: u8| if byte == b'/' { 0 } else { u16::from(byte) + 1 };
    let at = mismatch(a, b);
    match (a.get(at), b.get(at)) {
        (Some(x), Some(y)) => key(*x).cmp(&key(*y)),
        _ => a.len().cmp(&b.len()),
    }
}

/// The length of the common prefix of `a` and `b`, eight bytes at a time
/// (recorded paths share long prefixes: the cache, a tree's root).
fn mismatch(a: &[u8], b: &[u8]) -> usize {
    let length = a.len().min(b.len());
    let mut at = 0;
    while at + 8 <= length {
        let x = u64::from_le_bytes(a[at..at + 8].try_into().expect("8 bytes"));
        let y = u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"));
        if x != y {
            return at + ((x ^ y).trailing_zeros() / 8) as usize;
        }
        at += 8;
    }
    while at < length && a[at] == b[at] {
        at += 1;
    }
    at
}

/// [`inside`] over raw bytes sorted by [`path_order`]: the greatest root
/// not after `path` contains it, if any does (roots never nest).
fn inside_bytes(roots: &[&[u8]], path: &[u8]) -> bool {
    let at = roots.partition_point(|root| path_order(root, path) != std::cmp::Ordering::Greater);
    at > 0 && {
        let root = roots[at - 1];
        path.starts_with(root) && (path.len() == root.len() || path[root.len()] == b'/')
    }
}

/// [`per_tree_summary`] of an owned recording, without copying it.
fn per_tree_summary_owned(mut recording: Recording) -> Recording {
    fn sorted_bytes(paths: Vec<&Path>) -> Vec<&[u8]> {
        let mut paths: Vec<&[u8]> = paths
            .into_iter()
            .map(|path| path.as_os_str().as_bytes())
            .collect();
        paths.sort_by(|a, b| path_order(a, b));
        paths
    }
    let keep: Vec<bool> = {
        let roots = sorted_bytes(verified_roots(&recording));
        let links = sorted_bytes(tree_links(&recording));
        let keep =
            |observations: &[(std::path::PathBuf, crate::observed_fs::Observation)]| -> Vec<bool> {
                observations
                    .iter()
                    .map(|(path, _)| {
                        let path = path.as_os_str().as_bytes();
                        !inside_bytes(&roots, path) || inside_bytes(&links, path)
                    })
                    .collect()
            };
        // (Hundreds of thousands of observations: in chunks on threads.)
        let threads = threads_for(&recording).min(8);
        let chunk = recording.observations.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            let handles: Vec<_> = recording
                .observations
                .chunks(chunk)
                .map(|observations| scope.spawn(move || keep(observations)))
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("the per-tree selection panicked"))
                .collect()
        })
    };
    let mut keep = keep.into_iter();
    recording
        .observations
        .retain(|_| keep.next().unwrap_or(true));
    // (~/code keeps a tenth of them: the rest of the room goes back.)
    recording.observations.shrink_to_fit();
    for repository in &mut recording.repositories {
        let entries = std::mem::take(&mut repository.entries);
        repository.entries = entries
            .into_iter()
            .filter(|entry| is_per_tree_entry(repository, entry))
            .collect();
    }
    recording
}

/// Which checks a hit runs (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Observations outside verified trees or at or below a tree's
    /// symlinks, plus each tree's root, manifest and directories (the
    /// default, [`per_tree_summary`]).
    PerTree,
    /// Every observation and every INTEGRITY entry (`--verify_repo_tampering`
    /// / `BAZEL_RS_VERIFY_REPOS=full`).
    Full,
}

impl Policy {
    /// The policy of this command: full under the store's full verification
    /// mode (crate::repository_store::verify_mode), else per tree.
    pub fn current() -> Self {
        match crate::repository_store::verify_mode() {
            crate::repository_store::VerifyMode::Full => Self::Full,
            crate::repository_store::VerifyMode::Stat => Self::PerTree,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::PerTree => "per-tree",
            Self::Full => "full",
        }
    }

    /// The recording this policy validates.
    pub fn select(self, recording: &Recording) -> Recording {
        match self {
            Self::PerTree => per_tree_summary(recording),
            Self::Full => recording.clone(),
        }
    }

    /// [`Policy::select`] of an owned recording (no copy).
    pub fn select_owned(self, recording: Recording) -> Recording {
        match self {
            Self::PerTree => per_tree_summary_owned(recording),
            Self::Full => recording,
        }
    }
}

/// Below this many checks (observations plus integrity entries) a
/// validation runs on one thread.
pub const SINGLE_THREAD_CHECKS: usize = 4000;

/// The validation threads for `recording`: one below
/// [`SINGLE_THREAD_CHECKS`] checks, else min(available parallelism, 16).
pub fn threads_for(recording: &Recording) -> usize {
    let checks = recording.observations.len()
        + recording
            .repositories
            .iter()
            .map(|repository| repository.entries.len())
            .sum::<usize>();
    if checks < SINGLE_THREAD_CHECKS {
        1
    } else {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(16)
    }
}

impl Tally {
    /// Check one observation or integrity entry (see [`dry_run`]); a
    /// repository with a changed or racy entry joins `stale`.
    fn check(&mut self, stale: &mut BTreeSet<usize>, item: &Work<'_>) {
        let began = Instant::now();
        match item {
            Work::Observation(path, observation) => {
                self.observations += 1;
                match check(path, observation) {
                    Ok(Checked::Plain) => {}
                    Ok(Checked::Stat) => self.trusted_by_stat += 1,
                    Ok(Checked::Content { refresh, .. }) => {
                        self.content_checks += 1;
                        self.refreshable += usize::from(refresh);
                        if self.content_checked.len() < EXAMPLES {
                            self.content_checked.push(format!(
                                "{} {}",
                                observation.op.name(),
                                escape(path.as_os_str())
                            ));
                        }
                    }
                    Err(text) => self.mismatch(text),
                }
                self.observation_time += began.elapsed();
            }
            Work::Integrity(repository, entry) => {
                self.integrity += 1;
                if let Err(text) = check_integrity(entry) {
                    // A racy entry only sends its tree to the verification;
                    // a changed one too (which repairs or confirms it):
                    // neither is a mismatch of the snapshot by itself.
                    if stale.insert(*repository) && !entry.racy {
                        self.examples.push(text);
                    }
                }
                self.integrity_time += began.elapsed();
            }
        }
    }
}

/// Validate every observation of `recording` against the current
/// filesystem and the repository environment `environment` on `threads`
/// scoped threads (never stops early; see the module docs). One thread
/// runs inline, in place: no work list is built (an allocation in a large,
/// fragmented heap can cost milliseconds — the record mode runs this at the
/// end of a full analysis).
pub fn dry_run(recording: &Recording, threads: usize, environment: &Environment<'_>) -> Report {
    let started = Instant::now();
    let threads = threads.max(1);
    let items = || {
        let integrity =
            recording
                .repositories
                .iter()
                .enumerate()
                .flat_map(|(index, repository)| {
                    repository
                        .entries
                        .iter()
                        .map(move |entry| Work::Integrity(index, entry))
                });
        recording
            .observations
            .iter()
            .map(|(path, observation)| Work::Observation(path, observation))
            .chain(integrity)
    };
    let mut tallies = Vec::new();
    let mut stale_repositories = BTreeSet::new();
    let (setup_time, checks_time) = if threads == 1 {
        let setup_time = started.elapsed();
        let checks_started = Instant::now();
        let mut tally = Tally::default();
        for item in items() {
            tally.check(&mut stale_repositories, &item);
        }
        let checks_time = checks_started.elapsed();
        tallies.push(tally);
        (setup_time, checks_time)
    } else {
        let work: Vec<Work<'_>> = items().collect();
        let setup_time = started.elapsed();
        let checks_started = Instant::now();
        let cursor = AtomicUsize::new(0);
        let shared = Mutex::new((Vec::new(), BTreeSet::new()));
        let worker = || {
            let mut tally = Tally::default();
            let mut stale = BTreeSet::new();
            loop {
                let start = cursor.fetch_add(BLOCK, Ordering::Relaxed);
                if start >= work.len() {
                    break;
                }
                for item in &work[start..(start + BLOCK).min(work.len())] {
                    tally.check(&mut stale, item);
                }
            }
            let mut shared = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shared.0.push(tally);
            shared.1.extend(stale);
        };
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(worker);
            }
        });
        let checks_time = checks_started.elapsed();
        (tallies, stale_repositories) = shared
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (setup_time, checks_time)
    };
    let mut report = Report {
        threads,
        setup_time,
        checks_time,
        ..Report::default()
    };
    for tally in tallies {
        report.observations += tally.observations;
        report.trusted_by_stat += tally.trusted_by_stat;
        report.content_checks += tally.content_checks;
        report.refreshable += tally.refreshable;
        report.integrity += tally.integrity;
        report.mismatches += tally.mismatches;
        report.examples.extend(tally.examples);
        report.content_checked.extend(tally.content_checked);
        report.observation_time += tally.observation_time;
        report.integrity_time += tally.integrity_time;
    }
    report.examples.sort();
    report.examples.truncate(EXAMPLES);
    report.content_checked.sort();
    report.content_checked.truncate(EXAMPLES);
    report.repositories_to_verify = stale_repositories.len();
    let env_started = Instant::now();
    for (name, observation) in &recording.env {
        report.env += 1;
        if environment.digest(name) != observation.digest {
            report.mismatches += 1;
            if report.examples.len() < EXAMPLES {
                report
                    .examples
                    .push(format!("ENV {}: value changed", escape(name)));
            }
        }
    }
    report.env_time = env_started.elapsed();
    report.elapsed = started.elapsed();
    report
}

// ---- the hit's validation (L2-W5) ------------------------------------------

/// A key a hit's validation settled: the snapshot can be rewritten with it
/// (crate::snapshot::hit), so later hits trust it by stat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// `recording.observations[index]` (a READ or READDIR content check
    /// matched, and the file is settled now).
    Observation { index: usize, key: StatKey },
    /// `recording.repositories[tree].entries[entry]`, a racy entry whose
    /// tree verified against its manifest and is settled now.
    Integrity {
        tree: usize,
        entry: usize,
        key: StatKey,
    },
}

/// What a successful hit validation did.
#[derive(Clone, Debug, Default)]
pub struct Validated {
    /// Observations, environment variables and integrity entries checked.
    pub checks: usize,
    /// READ / READDIR observations re-read (racy or changed key).
    pub content_checks: usize,
    /// Repository trees verified against their manifests (a racy entry).
    pub trees_verified: usize,
    pub refresh: Vec<Refresh>,
    pub threads: usize,
    pub elapsed: Duration,
    /// Discovery listings that changed only by directories holding no
    /// package (see "Discovery listings" below).
    pub excused: Excused,
    /// Failed discovery listings (observation index, mismatch), decided
    /// once every other check passed.
    deferred: Vec<(usize, String)>,
}

enum Item {
    Observation(usize),
    Integrity(usize, usize),
}

/// One check of a hit: `Ok(refresh)` or the mismatch.
fn check_for_hit(
    recording: &Recording,
    item: &Item,
    verified: &Mutex<BTreeSet<usize>>,
    tally: &mut Validated,
) -> Result<Option<Refresh>, String> {
    match *item {
        Item::Observation(index) => {
            let (path, observation) = &recording.observations[index];
            match check(path, observation)? {
                Checked::Plain | Checked::Stat => Ok(None),
                Checked::Content { refresh, key } => {
                    tally.content_checks += 1;
                    Ok(refresh.then_some(Refresh::Observation { index, key }))
                }
            }
        }
        Item::Integrity(tree, entry_index) => {
            let repository = &recording.repositories[tree];
            let entry = &repository.entries[entry_index];
            let got = match fs::symlink_metadata(&entry.path) {
                Ok(metadata) => Ok((FileKind::of(metadata.file_type()), StatKey::of(&metadata))),
                Err(error) => Err(errno(&error)),
            };
            // A manifest rewritten since the recording — the warm probe of
            // any later full analysis refreshes a settled tree's stat
            // fingerprints into it (crate::repository_store::try_reuse) —
            // still describes the same content-addressed tree: its tree is
            // verified against it, like a racy entry, instead of a miss.
            let manifest_rewritten = got != entry.state
                && repository.manifest.as_deref() == Some(entry.path.as_path())
                && matches!(
                    (&got, &entry.state),
                    (Ok((FileKind::File, _)), Ok((FileKind::File, _)))
                );
            if got != entry.state && !manifest_rewritten {
                return Err(format!(
                    "INTEGRITY {}: lstat changed (repository {}; recorded {}, now {})",
                    escape(entry.path.as_os_str()),
                    repository.name,
                    integrity_state(&entry.state),
                    integrity_state(&got)
                ));
            }
            if !entry.racy && !manifest_rewritten {
                return Ok(None);
            }
            // Recorded within the racy window (or a rewritten manifest):
            // the tree's content decides (once per tree), then the current
            // key may be settled now. First checked the way its store's warm
            // check does before it reuses the tree — by stat where that
            // check trusts (the manifest's settled stat fingerprints, which
            // the rewrite refreshed), every file read under
            // --verify_repo_tampering — and only when that fails by reading
            // every file against the manifest's content. (Reading every
            // file always cost the first derived hit after `bazel-rs
            // affected`, whose analyses refresh the manifests, a re-read of
            // every repository tree.)
            let start = now_ns();
            let already = verified
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&tree);
            if !already {
                let manifest = repository.manifest.clone().ok_or_else(|| {
                    format!(
                        "INTEGRITY {}: racy entry of a tree without a manifest",
                        escape(entry.path.as_os_str())
                    )
                })?;
                let id = repository
                    .root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let published = crate::repository_store::PublishedTree {
                    kind: repository.kind,
                    id,
                    root: repository.root.clone(),
                    manifest,
                };
                if crate::repository_store::verify_as_reused(&published).is_err() {
                    // Not as its store would reuse it (a mode, a manifest
                    // of another form): its content against the manifest,
                    // every file read.
                    crate::repository_store::verify_published_tree(&published)
                        .map_err(|error| format!("repository {}: {error}", repository.name))?;
                }
                verified
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(tree);
                tally.trees_verified += 1;
            }
            Ok(match got {
                Ok((_, key)) if !key.racy(start) => Some(Refresh::Integrity {
                    tree,
                    entry: entry_index,
                    key,
                }),
                _ => None,
            })
        }
    }
}

/// An integrity entry's lstat outcome for diagnostics: `kind:dev:ino:size:mtime:ctime`
/// or `error:<errno>`.
fn integrity_state(state: &Result<(FileKind, StatKey), i32>) -> String {
    match state {
        Ok((kind, key)) => format!("{}:{key}", kind.letter() as char),
        Err(errno) => format!("error:{errno}"),
    }
}

/// Validate a snapshot's INPUTS for a hit (PLAN-L2 §1c): every check of
/// [`dry_run`] (environment digests against this command's repository
/// `environment`), stopping at the first mismatch, which is the error (the
/// reason a hit missed). A changed integrity entry misses (the full
/// analysis repairs or re-verifies its tree); a racy one, or a manifest
/// rewritten since the recording (a fingerprint refresh), verifies its tree
/// against its manifest. Below [`SINGLE_THREAD_CHECKS`] checks one thread
/// runs them in path order; otherwise min(available parallelism, 16)
/// threads take blocks in path order and stop past the earliest mismatch
/// found so far, so the reported mismatch is always the first failing
/// check in that order (environment, observations by path, integrity
/// entries), whatever the thread timing.
pub fn validate_for_hit(
    recording: &Recording,
    environment: &Environment<'_>,
) -> Result<Validated, String> {
    let started = Instant::now();
    let mut validated = Validated::default();
    for (name, observation) in &recording.env {
        validated.checks += 1;
        if environment.digest(name) != observation.digest {
            return Err(format!("ENV {}: value changed", escape(name)));
        }
    }
    let items: Vec<Item> = (0..recording.observations.len())
        .map(Item::Observation)
        .chain(
            recording
                .repositories
                .iter()
                .enumerate()
                .flat_map(|(tree, repository)| {
                    (0..repository.entries.len()).map(move |entry| Item::Integrity(tree, entry))
                }),
        )
        .collect();
    let threads = threads_for(recording);
    validated.threads = threads;
    validated.checks += items.len();
    let verified = Mutex::new(BTreeSet::new());
    if threads <= 1 {
        for (index, item) in items.iter().enumerate() {
            match check_for_hit(recording, item, &verified, &mut validated) {
                Ok(Some(refresh)) => validated.refresh.push(refresh),
                Ok(None) => {}
                Err(error) if deferrable(recording, item) => {
                    validated.deferred.push((index, error));
                }
                Err(error) => return Err(error),
            }
        }
    } else {
        let cursor = AtomicUsize::new(0);
        // The earliest failing index found so far: blocks are handed out in
        // order and every check before it still runs, so the minimum over
        // the failures found is the first failing check.
        let first_failure = AtomicUsize::new(usize::MAX);
        let results: Mutex<Vec<(usize, Result<Validated, String>)>> = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut tally = Validated::default();
                    let mut outcome = Ok(());
                    'blocks: loop {
                        let start = cursor.fetch_add(BLOCK, Ordering::Relaxed);
                        if start >= items.len() || start > first_failure.load(Ordering::Relaxed) {
                            break;
                        }
                        for (offset, item) in items[start..(start + BLOCK).min(items.len())]
                            .iter()
                            .enumerate()
                        {
                            let index = start + offset;
                            if index > first_failure.load(Ordering::Relaxed) {
                                break 'blocks;
                            }
                            match check_for_hit(recording, item, &verified, &mut tally) {
                                Ok(Some(refresh)) => tally.refresh.push(refresh),
                                Ok(None) => {}
                                Err(error) if deferrable(recording, item) => {
                                    tally.deferred.push((index, error));
                                }
                                Err(error) => {
                                    first_failure.fetch_min(index, Ordering::Relaxed);
                                    outcome = Err((index, error));
                                    break 'blocks;
                                }
                            }
                        }
                    }
                    let entry = match outcome {
                        Ok(()) => (usize::MAX, Ok(tally)),
                        Err((index, error)) => (index, Err(error)),
                    };
                    results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(entry);
                });
            }
        });
        let mut results = results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        results.sort_by_key(|(index, _)| *index);
        for (_, result) in results {
            let tally = result?;
            validated.content_checks += tally.content_checks;
            validated.trees_verified += tally.trees_verified;
            validated.refresh.extend(tally.refresh);
            validated.deferred.extend(tally.deferred);
        }
    }
    // Every other check passed: the changed discovery listings decide.
    let mut deferred = std::mem::take(&mut validated.deferred);
    if !deferred.is_empty() {
        deferred.sort_by_key(|(index, _)| *index);
        let candidates: Vec<usize> = deferred.iter().map(|(index, _)| *index).collect();
        let (excused, refused) = excuse_discovery_listings(recording, &candidates);
        if let Some((index, reason)) = refused.into_iter().min_by_key(|(index, _)| *index) {
            let mismatch = deferred
                .iter()
                .find(|(at, _)| *at == index)
                .map(|(_, mismatch)| mismatch.clone())
                .unwrap_or_default();
            return Err(match reason {
                Some(reason) => format!("{mismatch} ({reason})"),
                None => mismatch,
            });
        }
        validated.excused = excused;
    }
    validated.elapsed = started.elapsed();
    Ok(validated)
}

/// Whether a failed check is decided after the others: a discovery listing
/// (READDIR[dirs]), which may have changed only by directories holding no
/// package.
fn deferrable(recording: &Recording, item: &Item) -> bool {
    match *item {
        Item::Observation(index) => is_discovery_listing(&recording.observations[index].1.op),
        Item::Integrity(..) => false,
    }
}

/// Result of validating a snapshot when incremental analysis is enabled:
/// either a full hit ([`Self::Validated`]), an observation-only miss with
/// every changed observation index collected in the same pass
/// ([`Self::Changed`]), or an environment/integrity mismatch that incremental
/// analysis cannot attribute ([`Self::Unattributable`]).
pub enum HitOrChanged {
    Validated(Validated),
    Changed {
        first: String,
        changed: Vec<usize>,
        elapsed: Duration,
    },
    Unattributable {
        first: String,
        reason: String,
    },
}

/// Single-pass validation + changed-observation collection for incremental
/// lookups (avoids re-scanning all filesystem observations and integrity
/// entries a second time on a miss).
///
/// On a hit (0 mismatches, or only excused discovery listings) this performs
/// the exact same checks as [`validate_for_hit`]. On a miss it continues
/// scanning remaining blocks to collect all changed observations unless an
/// environment or tree-integrity mismatch makes the miss unattributable.
pub fn validate_or_collect_changes(
    recording: &Recording,
    environment: &Environment<'_>,
) -> HitOrChanged {
    let started = Instant::now();
    let mut validated = Validated::default();
    for (name, observation) in &recording.env {
        validated.checks += 1;
        if environment.digest(name) != observation.digest {
            let error = format!("ENV {}: value changed", escape(name));
            return HitOrChanged::Unattributable {
                first: error.clone(),
                reason: error,
            };
        }
    }
    let items: Vec<Item> = (0..recording.observations.len())
        .map(Item::Observation)
        .chain(
            recording
                .repositories
                .iter()
                .enumerate()
                .flat_map(|(tree, repository)| {
                    (0..repository.entries.len()).map(move |entry| Item::Integrity(tree, entry))
                }),
        )
        .collect();
    let threads = threads_for(recording);
    validated.threads = threads;
    validated.checks += items.len();
    let verified = Mutex::new(BTreeSet::new());

    struct WorkerOut {
        tally: Validated,
        changed_obs: Vec<usize>,
        first_non_deferrable: Option<(usize, String)>,
        first_integrity: Option<(usize, String)>,
    }

    let first_integrity_at = AtomicUsize::new(usize::MAX);
    let cursor = AtomicUsize::new(0);
    let worker = || {
        let mut out = WorkerOut {
            tally: Validated::default(),
            changed_obs: Vec::new(),
            first_non_deferrable: None,
            first_integrity: None,
        };
        'blocks: loop {
            let start = cursor.fetch_add(BLOCK, Ordering::Relaxed);
            if start >= items.len() || start > first_integrity_at.load(Ordering::Relaxed) {
                break;
            }
            for (offset, item) in items[start..(start + BLOCK).min(items.len())]
                .iter()
                .enumerate()
            {
                let index = start + offset;
                if index > first_integrity_at.load(Ordering::Relaxed) {
                    break 'blocks;
                }
                match check_for_hit(recording, item, &verified, &mut out.tally) {
                    Ok(Some(refresh)) => out.tally.refresh.push(refresh),
                    Ok(None) => {}
                    Err(error) => match *item {
                        Item::Observation(obs_index) => {
                            out.changed_obs.push(obs_index);
                            if deferrable(recording, item) {
                                out.tally.deferred.push((index, error));
                            } else if out
                                .first_non_deferrable
                                .as_ref()
                                .is_none_or(|(first, _)| index < *first)
                            {
                                out.first_non_deferrable = Some((index, error));
                            }
                        }
                        Item::Integrity(..) => {
                            first_integrity_at.fetch_min(index, Ordering::Relaxed);
                            if out
                                .first_non_deferrable
                                .as_ref()
                                .is_none_or(|(first, _)| index < *first)
                            {
                                out.first_non_deferrable = Some((index, error.clone()));
                            }
                            out.first_integrity = Some((index, error));
                            break 'blocks;
                        }
                    },
                }
            }
        }
        out
    };

    let outcomes: Vec<WorkerOut> = if threads <= 1 {
        vec![worker()]
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads).map(|_| scope.spawn(worker)).collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("validation worker panicked"))
                .collect()
        })
    };

    let mut changed = Vec::new();
    let mut first_non_deferrable: Option<(usize, String)> = None;
    let mut first_integrity: Option<(usize, String)> = None;
    for out in outcomes {
        validated.content_checks += out.tally.content_checks;
        validated.trees_verified += out.tally.trees_verified;
        validated.refresh.extend(out.tally.refresh);
        validated.deferred.extend(out.tally.deferred);
        changed.extend(out.changed_obs);
        if let Some((idx, err)) = out.first_non_deferrable
            && first_non_deferrable
                .as_ref()
                .is_none_or(|(best, _)| idx < *best)
        {
            first_non_deferrable = Some((idx, err));
        }
        if let Some((idx, err)) = out.first_integrity
            && first_integrity.as_ref().is_none_or(|(best, _)| idx < *best)
        {
            first_integrity = Some((idx, err));
        }
    }

    if let Some((_, reason)) = first_integrity {
        let first = first_non_deferrable
            .map(|(_, err)| err)
            .unwrap_or_else(|| reason.clone());
        return HitOrChanged::Unattributable { first, reason };
    }

    let mut deferred = std::mem::take(&mut validated.deferred);
    if first_non_deferrable.is_none() {
        // Every non-deferrable check passed: changed discovery listings decide.
        if !deferred.is_empty() {
            deferred.sort_by_key(|(index, _)| *index);
            let candidates: Vec<usize> = deferred.iter().map(|(index, _)| *index).collect();
            let (excused, refused) = excuse_discovery_listings(recording, &candidates);
            if let Some((index, reason)) = refused.into_iter().min_by_key(|(index, _)| *index) {
                let mismatch = deferred
                    .iter()
                    .find(|(at, _)| *at == index)
                    .map(|(_, mismatch)| mismatch.clone())
                    .unwrap_or_default();
                let first = match reason {
                    Some(reason) => format!("{mismatch} ({reason})"),
                    None => mismatch,
                };
                changed.sort_unstable();
                let excused: BTreeSet<usize> = excused.indices.into_iter().collect();
                changed.retain(|index| !excused.contains(index));
                return HitOrChanged::Changed {
                    first,
                    changed,
                    elapsed: started.elapsed(),
                };
            }
            validated.excused = excused;
        }
        validated.elapsed = started.elapsed();
        return HitOrChanged::Validated(validated);
    }

    let (_, first) = first_non_deferrable.expect("checked above");
    changed.sort_unstable();
    if !deferred.is_empty() {
        deferred.sort_by_key(|(index, _)| *index);
        let candidates: Vec<usize> = deferred.iter().map(|(index, _)| *index).collect();
        let (excused, _) = excuse_discovery_listings(recording, &candidates);
        let excused: BTreeSet<usize> = excused.indices.into_iter().collect();
        changed.retain(|index| !excused.contains(index));
    }
    HitOrChanged::Changed {
        first,
        changed,
        elapsed: started.elapsed(),
    }
}

/// Every observation of `recording` that does not hold now (indices into
/// `recording.observations`, sorted), for incremental analysis
/// (crate::snapshot::incremental): a changed environment digest or tree
/// integrity entry, or a racy tree that no longer verifies, is a change it
/// cannot attribute to a package — the error, naming it.
pub fn changed_observations(
    recording: &Recording,
    environment: &Environment<'_>,
) -> Result<Vec<usize>, String> {
    for (name, observation) in &recording.env {
        if environment.digest(name) != observation.digest {
            return Err(format!("ENV {}: value changed", escape(name)));
        }
    }
    let items: Vec<Item> = (0..recording.observations.len())
        .map(Item::Observation)
        .chain(
            recording
                .repositories
                .iter()
                .enumerate()
                .flat_map(|(tree, repository)| {
                    (0..repository.entries.len()).map(move |entry| Item::Integrity(tree, entry))
                }),
        )
        .collect();
    let threads = threads_for(recording);
    let verified = Mutex::new(BTreeSet::new());
    let changed: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    let failure: Mutex<Option<(usize, String)>> = Mutex::new(None);
    let cursor = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let worker = || {
        let mut found = Vec::new();
        let mut tally = Validated::default();
        'blocks: loop {
            let start = cursor.fetch_add(BLOCK, Ordering::Relaxed);
            if start >= items.len() || stop.load(Ordering::Relaxed) {
                break;
            }
            for (offset, item) in items[start..(start + BLOCK).min(items.len())]
                .iter()
                .enumerate()
            {
                match item {
                    Item::Observation(index) => {
                        let (path, observation) = &recording.observations[*index];
                        if check(path, observation).is_err() {
                            found.push(*index);
                        }
                    }
                    Item::Integrity(..) => {
                        if let Err(error) = check_for_hit(recording, item, &verified, &mut tally) {
                            let mut failure = failure
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let at = start + offset;
                            if failure.as_ref().is_none_or(|(first, _)| at < *first) {
                                *failure = Some((at, error));
                            }
                            stop.store(true, Ordering::Relaxed);
                            break 'blocks;
                        }
                    }
                }
            }
        }
        changed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(found);
    };
    if threads <= 1 {
        worker();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(worker);
            }
        });
    }
    if let Some((_, error)) = failure
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(error);
    }
    let mut changed = changed
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    changed.sort_unstable();
    // Discovery listings that changed only by directories holding no
    // package changed nothing discovery found: not changes.
    let candidates: Vec<usize> = changed
        .iter()
        .copied()
        .filter(|index| is_discovery_listing(&recording.observations[*index].1.op))
        .collect();
    if !candidates.is_empty() {
        let (excused, _) = excuse_discovery_listings(recording, &candidates);
        let excused: BTreeSet<usize> = excused.indices.into_iter().collect();
        changed.retain(|index| !excused.contains(index));
    }
    Ok(changed)
}

// ---- discovery listings (incr-newdir) --------------------------------------
//
// Package discovery (`//x/...`, crate::workspace::discover_packages_skipping)
// is the only reader of READDIR[dirs] listings: it walks every subdirectory
// it lists (recording that subdirectory's own READDIR[dirs] and the STATs of
// its BUILD.bazel / BUILD), but those it skips (reserved or invalid names,
// ignored paths, store prefixes), which it records as an LSTAT. So every
// directory of a recorded discovery listing has an observation at its path.
//
// A directory written beside sources (a test's `__pycache__`, an editor's or
// a tool's cache) changes the listing of its parent, which used to be a
// miss — and, a listing of the target patterns, a full analysis. A changed
// discovery listing of directory D is excused when
//
//   1. the directories the recording saw directly below D — a discovery
//      listing (READDIR[dirs]) or an LSTAT that found a directory at D/c;
//      or that without the LSTAT-only ones with observations below them (a
//      glob lstats what it descends into: a merged incremental save may
//      hold that of a directory added after the listing) — with their type
//      now (a directory, if gone), digest to the recorded listing: the
//      recorded listing is exactly that set, so D's listing changed only by
//      the directories it holds now that are not in it (*added*) and those
//      in it that it no longer holds (*removed*). Which observations count
//      as "seen" only decides whether the digest matches (a wrong choice is
//      a miss, never a false hit);
//   2. every removed directory is gone (lstat ENOENT: nothing below it
//      resolves, so every positive observation the recording made below it
//      — a BUILD file's STAT, a package — fails on its own, while discovery
//      no longer lists it);
//   3. every added directory is a directory (not of unknown type) whose
//      tree holds no BUILD.bazel / BUILD at any depth, with every directory
//      listable and every entry's type readable — checked now by a walk of
//      every subdirectory (not following links, as discovery; a superset of
//      what discovery walks: ignored paths and invalid names too), so
//      discovery's walk of it finds no package and no error;
//
// and a changed discovery listing at or below a removed directory, whose
// recorded outcome is a listing, is excused (discovery no longer walks it).
// Then discovery finds the packages it found, with the same errors (none),
// given every other observation holds — which the other checks decide.
// Nothing else reads these listings: a glob records its own projection of a
// directory (a new directory a pattern can descend into is a miss, and a
// change incremental analysis attributes to the globbing package).
// `.bazelignore`, REPO.bazel and `--deleted_packages` are READs and the key.
//
// The excused listing keeps its recorded outcome and key (no refresh): the
// next lookup checks it again, so a BUILD file added in the new directory
// later is a miss then.

/// Discovery listings a validation excused although they changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Excused {
    /// Indices into the recording's observations, sorted.
    pub indices: Vec<usize>,
    /// Directories added to an excused listing (they hold no package).
    pub added: Vec<PathBuf>,
    /// Directories removed from an excused listing (gone now).
    pub removed: Vec<PathBuf>,
    /// Directories the walk of the added ones listed.
    pub walked: usize,
}

impl Excused {
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// Whether `path` is an excused listing's path among `recording`'s.
    pub fn excuses_listing(&self, recording: &Recording, path: &Path) -> bool {
        self.indices.iter().any(|index| {
            recording
                .observations
                .get(*index)
                .is_some_and(|(at, _)| at == path)
        })
    }

    /// Whether `path` lies at or below an added directory.
    pub fn below_added(&self, path: &Path) -> bool {
        self.added.iter().any(|added| path.starts_with(added))
    }
}

/// A READDIR of package discovery.
pub fn is_discovery_listing(op: &Op) -> bool {
    matches!(op, Op::ReadDir(crate::observed_fs::Projection::Directories))
}

/// The directories the walks of added directories list at most, per
/// validation: more is a miss (the full analysis walks them).
const ADDED_WALK_BUDGET: usize = 10_000;

/// The order of a recording's observations: a recorder's (`Path` order), a
/// merged incremental save's (bytes), or neither (then searched linearly).
#[derive(Clone, Copy)]
enum Order {
    Path,
    Bytes,
    Unsorted,
}

/// Prefix searches over a recording's observation paths.
struct Paths<'a> {
    observations: &'a [(PathBuf, Observation)],
    order: Order,
}

impl<'a> Paths<'a> {
    fn new(observations: &'a [(PathBuf, Observation)]) -> Self {
        let bytes = |index: usize| observations[index].0.as_os_str().as_bytes();
        let sorted_by = |order: &dyn Fn(&[u8], &[u8]) -> std::cmp::Ordering| {
            (1..observations.len()).all(|at| order(bytes(at - 1), bytes(at)).is_le())
        };
        let order = if sorted_by(&path_order) {
            Order::Path
        } else if sorted_by(&|a: &[u8], b: &[u8]| a.cmp(b)) {
            Order::Bytes
        } else {
            Order::Unsorted
        };
        Self {
            observations,
            order,
        }
    }

    fn bytes(&self, index: usize) -> &'a [u8] {
        self.observations[index].0.as_os_str().as_bytes()
    }

    /// The observations whose path starts with the bytes `prefix` (a
    /// contiguous run in either lexicographic order).
    fn starting_with(&self, prefix: &[u8]) -> Vec<usize> {
        let order: fn(&[u8], &[u8]) -> std::cmp::Ordering = match self.order {
            Order::Path => path_order,
            Order::Bytes => |a, b| a.cmp(b),
            Order::Unsorted => {
                return (0..self.observations.len())
                    .filter(|index| self.bytes(*index).starts_with(prefix))
                    .collect();
            }
        };
        let start = self
            .observations
            .partition_point(|(path, _)| order(path.as_os_str().as_bytes(), prefix).is_lt());
        (start..self.observations.len())
            .take_while(|index| self.bytes(*index).starts_with(prefix))
            .collect()
    }

    /// The directories the recording saw directly below `directory`, in
    /// two readings: every one with a discovery listing of it or an LSTAT
    /// that found a directory; and those but the directories only an LSTAT
    /// saw that have observations below them — a skipped directory's
    /// record has none, but a glob also lstats the directories it descends
    /// into, and a merged incremental save may hold that of a directory
    /// added after the listing (it re-analyzed the glob, not discovery).
    fn directories_below(&self, directory: &Path) -> [BTreeSet<&'a OsStr>; 2] {
        let mut prefix = directory.as_os_str().as_bytes().to_vec();
        prefix.push(b'/');
        let mut listed = BTreeSet::new();
        let mut lstat = BTreeSet::new();
        for index in self.starting_with(&prefix) {
            let (path, observation) = &self.observations[index];
            let name = &path.as_os_str().as_bytes()[prefix.len()..];
            if name.is_empty() || name.contains(&b'/') {
                continue;
            }
            match (&observation.op, &observation.outcome) {
                (op, Outcome::Listing { .. }) if is_discovery_listing(op) => {
                    listed.insert(OsStr::from_bytes(name));
                }
                (Op::Lstat, Outcome::Kind(FileKind::Dir)) => {
                    lstat.insert(OsStr::from_bytes(name));
                }
                _ => {}
            }
        }
        let mut all = listed.clone();
        all.extend(lstat.iter().copied());
        let mut skipped = listed;
        skipped.extend(lstat.into_iter().filter(|name| {
            let mut below = prefix.clone();
            below.extend_from_slice(name.as_bytes());
            below.push(b'/');
            self.starting_with(&below).is_empty()
        }));
        [all, skipped]
    }
}

/// Decide the changed discovery listings `candidates` (indices into
/// `recording.observations`, each a READDIR[dirs] whose check failed): the
/// excused ones, and the others with why (`None`: the check's own mismatch
/// stands).
fn excuse_discovery_listings(
    recording: &Recording,
    candidates: &[usize],
) -> (Excused, Vec<(usize, Option<String>)>) {
    let paths = Paths::new(&recording.observations);
    let mut excused = Excused::default();
    let mut refused = Vec::new();
    let mut below_removed = Vec::new();
    let mut budget = ADDED_WALK_BUDGET;
    for &index in candidates {
        let (directory, observation) = &recording.observations[index];
        let Outcome::Listing { digest, .. } = &observation.outcome else {
            refused.push((index, None));
            continue;
        };
        if !is_discovery_listing(&observation.op) {
            refused.push((index, None));
            continue;
        }
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            // Gone (or no longer a directory): excused below a removed one.
            _ => {
                below_removed.push(index);
                continue;
            }
        }
        match excuse_listing(&paths, directory, digest, &mut budget) {
            Ok((added, removed, walked)) => {
                excused.indices.push(index);
                excused.added.extend(added);
                excused.removed.extend(removed);
                excused.walked += walked;
            }
            Err(reason) => refused.push((index, Some(reason))),
        }
    }
    for index in below_removed {
        let (directory, observation) = &recording.observations[index];
        let listed = matches!(observation.outcome, Outcome::Listing { .. });
        if listed
            && excused
                .removed
                .iter()
                .any(|removed| directory.starts_with(removed))
        {
            excused.indices.push(index);
        } else {
            refused.push((index, None));
        }
    }
    excused.indices.sort_unstable();
    excused.added.sort();
    excused.removed.sort();
    (excused, refused)
}

/// Excuse the changed discovery listing of `directory` (see "discovery
/// listings"): the added and the removed directories, and how many
/// directories the walk of the added ones listed.
fn excuse_listing(
    paths: &Paths<'_>,
    directory: &Path,
    recorded: &[u8; 32],
    budget: &mut usize,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, usize), String> {
    let projection = crate::observed_fs::Projection::Directories;
    let mut now = Vec::new();
    for entry in fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let kind = entry.file_type().ok().map(FileKind::of);
        if projection.digests(directory, &name, kind) {
            now.push((name, kind.map_or(b'e', FileKind::letter)));
        }
    }
    // The recorded listing must be exactly the directories the recording
    // saw below `directory`: then those it does not list now are removed,
    // and those it lists now but the recording never saw are added.
    let now: BTreeMap<OsString, u8> = now.into_iter().collect();
    let seen = paths
        .directories_below(directory)
        .into_iter()
        .find(|seen| {
            let mut expected: Vec<(OsString, u8)> = seen
                .iter()
                .map(|name| (name.to_os_string(), now.get(*name).copied().unwrap_or(b'd')))
                .collect();
            listing_digest(&mut expected) == *recorded
        })
        .ok_or_else(|| "not only directories added or removed".to_owned())?;
    let added: Vec<(&OsString, u8)> = now
        .iter()
        .filter(|(name, _)| !seen.contains(name.as_os_str()))
        .map(|(name, letter)| (name, *letter))
        .collect();
    let removed: Vec<&OsStr> = seen
        .iter()
        .copied()
        .filter(|name| !now.contains_key(*name))
        .collect();
    let mut removed_paths = Vec::new();
    for name in removed {
        let path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => removed_paths.push(path),
            _ => {
                return Err(format!(
                    "{} is no longer a directory but exists",
                    escape(name)
                ));
            }
        }
    }
    let mut added_paths = Vec::new();
    let mut walked = 0;
    for (name, letter) in added {
        if letter != b'd' {
            return Err(format!("new entry {} of unknown type", escape(name)));
        }
        let path = directory.join(name);
        walked += holds_no_package(&path, budget)
            .map_err(|reason| format!("new directory {}: {reason}", escape(name)))?;
        added_paths.push(path);
    }
    Ok((added_paths, removed_paths, walked))
}

/// Walk `root` (every subdirectory, not following links) as package
/// discovery would and find no package: no BUILD.bazel or BUILD exists in
/// any directory (as `metadata` sees them: discovery's `is_regular_file`;
/// anything there, of any type, refuses), every directory lists and every
/// entry's type reads. The directories listed, at most `budget` in all.
fn holds_no_package(root: &Path, budget: &mut usize) -> Result<usize, String> {
    let mut pending = vec![root.to_path_buf()];
    let mut walked = 0;
    while let Some(directory) = pending.pop() {
        if *budget == 0 {
            return Err(format!(
                "more than {ADDED_WALK_BUDGET} new directories to check"
            ));
        }
        *budget -= 1;
        walked += 1;
        for marker in ["BUILD.bazel", "BUILD"] {
            let path = directory.join(marker);
            match fs::metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => return Err(format!("{} exists", escape(path.as_os_str()))),
                Err(error) => return Err(format!("{}: {error}", escape(path.as_os_str()))),
            }
        }
        let entries = fs::read_dir(&directory)
            .map_err(|error| format!("{}: {error}", escape(directory.as_os_str())))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("{}: {error}", escape(directory.as_os_str())))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("{}: {error}", escape(entry.path().as_os_str())))?;
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(walked)
}

/// Apply settled keys to the recording (a racy observation or entry that a
/// hit's content check confirmed becomes trusted by stat).
pub fn apply_refresh(recording: &mut Recording, refresh: &[Refresh]) {
    for refresh in refresh {
        match *refresh {
            Refresh::Observation { index, key } => {
                if let Some((_, observation)) = recording.observations.get_mut(index) {
                    match &mut observation.outcome {
                        Outcome::Read { key: old, racy, .. }
                        | Outcome::Listing { key: old, racy, .. } => {
                            *old = key;
                            *racy = false;
                        }
                        _ => {}
                    }
                }
            }
            Refresh::Integrity { tree, entry, key } => {
                if let Some(entry) = recording
                    .repositories
                    .get_mut(tree)
                    .and_then(|repository| repository.entries.get_mut(entry))
                {
                    if let Ok((_, old)) = &mut entry.state {
                        *old = key;
                    }
                    entry.racy = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observed_fs::Projection;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn observation(op: Op, outcome: Outcome) -> Observation {
        Observation { op, outcome }
    }

    fn key(path: &Path) -> StatKey {
        StatKey::of(&fs::symlink_metadata(path).unwrap())
    }

    #[test]
    fn unchanged_inputs_validate_and_edits_are_found() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("BUILD"), b"x").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        let sha: [u8; 32] = Sha256::digest(b"x").into();
        let mut listing = vec![(std::ffi::OsString::from("sub"), b'd')];
        let recording = Recording {
            window_start_ns: 0,
            window: None,
            observations: vec![
                (
                    root.join("BUILD"),
                    observation(
                        Op::Read,
                        Outcome::Read {
                            sha256: sha,
                            key: key(&root.join("BUILD")),
                            racy: true,
                        },
                    ),
                ),
                (
                    root.to_path_buf(),
                    observation(
                        Op::ReadDir(Projection::Directories),
                        Outcome::Listing {
                            digest: listing_digest(&mut listing),
                            entries: 1,
                            key: StatKey::default(),
                            racy: false,
                        },
                    ),
                ),
                (
                    root.join("missing"),
                    observation(Op::Stat, Outcome::Error(2)),
                ),
            ],
            env: Vec::new(),
            repositories: Vec::new(),
            selections: Vec::new(),
            crossed: Vec::new(),
            taints: BTreeMap::new(),
            plan_registered: None,
        };
        let report = dry_run(&recording, 4, &Environment::default());
        assert_eq!(report.mismatches, 0, "{:?}", report.examples);
        assert_eq!(report.content_checks, 2);
        // A new file does not change a directories-only listing; a new
        // subdirectory and a content edit do.
        fs::write(root.join("new.go"), b"package x").unwrap();
        assert_eq!(
            dry_run(&recording, 2, &Environment::default()).mismatches,
            0
        );
        fs::create_dir(root.join("sub2")).unwrap();
        fs::write(root.join("BUILD"), b"y").unwrap();
        fs::write(root.join("missing"), b"").unwrap();
        let report = dry_run(&recording, 1, &Environment::default());
        assert_eq!(report.mismatches, 3, "{:?}", report.examples);
    }

    /// The recording of discovering the packages below the workspace
    /// `root` (`//...`, `src/ignored` ignored) and what it found.
    fn discovery(root: &Path) -> (Vec<String>, Recording) {
        let ignored =
            crate::ignored::IgnoredSubdirectories::new(vec!["src/ignored".to_owned()], Vec::new());
        let (packages, recording) = crate::observed_fs::record_private(|| {
            crate::workspace::discover_packages(root, "", &ignored).unwrap()
        });
        (packages, recording)
    }

    fn discovery_workspace() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(root.join("MODULE.bazel"), b"").unwrap();
        for directory in [
            "src/a/data",
            "src/b",
            "src/ignored/x",
            "src/c/d",
            ".git/objects",
        ] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("src/a/BUILD.bazel"), b"").unwrap();
        fs::write(root.join("src/b/BUILD"), b"").unwrap();
        (temp, root)
    }

    /// A directory without a BUILD file at any depth added below a listing
    /// discovery walked (a test's `__pycache__`) is excused — the hit
    /// validates, incremental analysis sees no change — and the next one
    /// still checks it: a BUILD file added in it later is a miss.
    #[test]
    fn discovery_listings_excuse_new_directories_without_packages() {
        let (_temp, root) = discovery_workspace();
        let (packages, recording) = discovery(&root);
        assert_eq!(packages, ["src/a", "src/b"]);
        // Skipped directories are recorded (LSTAT), walked ones listed.
        let lstat = |path: &str| {
            recording.observations.iter().any(|(at, observation)| {
                *at == root.join(path)
                    && observation.op == Op::Lstat
                    && observation.outcome == Outcome::Kind(FileKind::Dir)
            })
        };
        assert!(lstat(".git") && lstat("src/ignored"));
        let environment = Environment::default();
        assert!(
            validate_for_hit(&recording, &environment)
                .unwrap()
                .excused
                .is_empty()
        );

        fs::create_dir_all(root.join("src/a/__pycache__")).unwrap();
        fs::write(root.join("src/a/__pycache__/x.pyc"), b"").unwrap();
        fs::create_dir_all(root.join("src/c/d/.cache/deep/er")).unwrap();
        // An ignored directory's new subdirectory is no listing discovery made.
        fs::create_dir_all(root.join("src/ignored/new")).unwrap();
        assert_eq!(dry_run(&recording, 1, &environment).mismatches, 2);
        let validated = validate_for_hit(&recording, &environment).unwrap();
        assert_eq!(
            validated.excused.added,
            [root.join("src/a/__pycache__"), root.join("src/c/d/.cache")]
        );
        assert_eq!(validated.excused.indices.len(), 2);
        assert_eq!(validated.excused.walked, 4);
        assert!(validated.refresh.iter().all(|refresh| match refresh {
            Refresh::Observation { index, .. } => !validated.excused.indices.contains(index),
            Refresh::Integrity { .. } => true,
        }));
        assert!(
            changed_observations(&recording, &environment)
                .unwrap()
                .is_empty()
        );
        // Discovery agrees: the same packages.
        assert_eq!(discovery(&root).0, packages);

        // A BUILD file deeper in the new directory: a new package, a miss.
        fs::write(root.join("src/c/d/.cache/deep/BUILD"), b"").unwrap();
        let error = validate_for_hit(&recording, &environment).unwrap_err();
        assert!(
            error.starts_with(&format!(
                "READDIR[dirs] {}: listing changed (new directory .cache: ",
                root.join("src/c/d").display()
            )) && error.ends_with("/deep/BUILD exists)"),
            "{error}"
        );
        let changed = changed_observations(&recording, &environment).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(recording.observations[changed[0]].0, root.join("src/c/d"));
        assert_eq!(
            discovery(&root).0,
            ["src/a", "src/b", "src/c/d/.cache/deep"]
        );
        fs::remove_file(root.join("src/c/d/.cache/deep/BUILD")).unwrap();
        // A dangling BUILD link is no package (discovery and Bazel's isFile agree),
        // so it is excused; a directory named BUILD refuses (conservatively).
        std::os::unix::fs::symlink("nowhere", root.join("src/c/d/.cache/BUILD.bazel")).unwrap();
        assert!(validate_for_hit(&recording, &environment).is_ok());
        fs::remove_file(root.join("src/c/d/.cache/BUILD.bazel")).unwrap();
        fs::create_dir(root.join("src/c/d/.cache/BUILD")).unwrap();
        assert!(validate_for_hit(&recording, &environment).is_err());
        fs::remove_dir(root.join("src/c/d/.cache/BUILD")).unwrap();
        assert!(validate_for_hit(&recording, &environment).is_ok());

        // Another change of the listing (a directory became a link) is not
        // excused, nor a new file where a directory was listed.
        fs::remove_dir_all(root.join("src/c/d")).unwrap();
        std::os::unix::fs::symlink("../a", root.join("src/c/d")).unwrap();
        assert!(validate_for_hit(&recording, &environment).is_err());
    }

    /// Removed directories that held no package are excused with every
    /// listing below them; one that held a package, or that is anything but
    /// gone, is a miss.
    #[test]
    fn discovery_listings_excuse_removed_directories_without_packages() {
        let (_temp, root) = discovery_workspace();
        let (packages, recording) = discovery(&root);
        let environment = Environment::default();
        fs::remove_dir_all(root.join("src/c")).unwrap();
        let validated = validate_for_hit(&recording, &environment).unwrap();
        assert_eq!(validated.excused.removed, [root.join("src/c")]);
        // src's listing, src/c's and src/c/d's.
        assert_eq!(validated.excused.indices.len(), 3);
        assert!(
            changed_observations(&recording, &environment)
                .unwrap()
                .is_empty()
        );
        assert_eq!(discovery(&root).0, packages);
        // Removing the ignored directory (recorded by its LSTAT) is a miss:
        // the LSTAT itself changed.
        fs::remove_dir_all(root.join("src/ignored")).unwrap();
        let error = validate_for_hit(&recording, &environment).unwrap_err();
        assert!(error.starts_with("LSTAT "), "{error}");
        fs::create_dir_all(root.join("src/ignored/x")).unwrap();
        // A removed package: its BUILD file's STAT fails.
        fs::remove_dir_all(root.join("src/b")).unwrap();
        let error = validate_for_hit(&recording, &environment).unwrap_err();
        assert!(error.starts_with("STAT "), "{error}");
        fs::create_dir_all(root.join("src/b")).unwrap();
        fs::write(root.join("src/b/BUILD"), b"").unwrap();
        assert!(validate_for_hit(&recording, &environment).is_ok());
        // src/c now a link to a directory: not gone, a miss (a link to a
        // package is one by its BUILD file's STAT already).
        std::os::unix::fs::symlink("ignored", root.join("src/c")).unwrap();
        let error = validate_for_hit(&recording, &environment).unwrap_err();
        assert!(
            error.contains("c is no longer a directory but exists"),
            "{error}"
        );
    }

    /// The prefix searches work over a recorder's order, a merged save's
    /// byte order and no order at all.
    #[test]
    fn discovery_listing_searches_take_any_order() {
        let (_temp, root) = discovery_workspace();
        let (_, recording) = discovery(&root);
        fs::create_dir_all(root.join("src/a/__pycache__")).unwrap();
        fs::create_dir_all(root.join("src/a-b")).unwrap();
        fs::write(root.join("src/a-b/BUILD"), b"").unwrap();
        let environment = Environment::default();
        // A new package beside an old one whose name it extends: a miss.
        assert!(validate_for_hit(&recording, &environment).is_err());
        fs::remove_dir_all(root.join("src/a-b")).unwrap();
        let mut bytes = recording.clone();
        bytes
            .observations
            .sort_by(|(a, _), (b, _)| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
        let mut reversed = recording.clone();
        reversed.observations.reverse();
        for recording in [&recording, &bytes, &reversed] {
            let validated = validate_for_hit(recording, &environment).unwrap();
            assert_eq!(validated.excused.added, [root.join("src/a/__pycache__")]);
        }
    }

    #[test]
    fn per_tree_summary_keeps_outside_observations_and_tree_heads() {
        use crate::observed_fs::{FileKind, IntegrityEntry, RepositoryRecord};
        let entry = |path: &str, kind: FileKind| IntegrityEntry {
            path: path.into(),
            state: Ok((kind, StatKey::default())),
            racy: false,
        };
        let stat = |path: &str| (path.into(), observation(Op::Stat, Outcome::Error(2)));
        let recording = Recording {
            observations: vec![
                (
                    "/c/trees/a".into(),
                    observation(Op::Canon, Outcome::Error(2)),
                ),
                stat("/c/trees/a/BUILD"),
                // Read through the tree's links: a host directory listed
                // (and its BUILD looked up) under the logical path.
                stat("/c/trees/a/inc"),
                stat("/c/trees/a/inc/sub/BUILD"),
                stat("/c/trees/a/include"),
                stat("/c/trees/a/lib/link"),
                stat("/c/trees/a/lib/linked"),
                stat("/c/trees/ab/x"),
                // A tree whose root is a link: everything below it.
                stat("/c/trees/r/BUILD"),
                stat("/ws/BUILD"),
            ],
            repositories: vec![
                RepositoryRecord {
                    kind: "registry",
                    name: "a".into(),
                    root: "/c/trees/a".into(),
                    manifest: Some("/c/trees/a.json".into()),
                    entries: vec![
                        entry("/c/trees/a.json", FileKind::File),
                        entry("/c/trees/a", FileKind::Dir),
                        entry("/c/trees/a/BUILD", FileKind::File),
                        entry("/c/trees/a/inc", FileKind::Symlink),
                        entry("/c/trees/a/lib", FileKind::Dir),
                        entry("/c/trees/a/lib/link", FileKind::Symlink),
                    ],
                },
                RepositoryRecord {
                    kind: "direct",
                    name: "r".into(),
                    root: "/c/trees/r".into(),
                    manifest: Some("/c/manifests/r.json".into()),
                    entries: vec![
                        entry("/c/manifests/r.json", FileKind::Symlink),
                        entry("/c/trees/r", FileKind::Symlink),
                    ],
                },
            ],
            ..Recording::default()
        };
        assert_eq!(observations_inside_verified_trees(&recording), (8, 4));
        let summary = per_tree_summary(&recording);
        let kept: Vec<_> = summary
            .observations
            .iter()
            .map(|(path, _)| path.to_str().unwrap())
            .collect();
        assert_eq!(
            kept,
            [
                "/c/trees/a/inc",
                "/c/trees/a/inc/sub/BUILD",
                "/c/trees/a/lib/link",
                "/c/trees/ab/x",
                "/c/trees/r/BUILD",
                "/ws/BUILD"
            ]
        );
        let entries: Vec<_> = summary.repositories[0]
            .entries
            .iter()
            .map(|entry| entry.path.to_str().unwrap())
            .collect();
        // The root, the manifest and the directories (L2-W5f review F3):
        // not the files, not the links.
        assert_eq!(entries, ["/c/trees/a.json", "/c/trees/a", "/c/trees/a/lib"]);
        assert_eq!(Policy::Full.select(&recording).observations.len(), 10);
        // The owned selection (the save's) selects the same.
        let owned = Policy::PerTree.select_owned(recording.clone());
        assert_eq!(owned.observations, summary.observations);
        assert_eq!(owned.repositories, summary.repositories);
        assert_eq!(
            Policy::Full.select_owned(recording.clone()).observations,
            recording.observations
        );
    }

    /// A hit's validation: racy reads are compared by content (a fresh file
    /// is not settled, so nothing is refreshed), and the first change of a
    /// read, a variable or an integrity entry is the miss's reason.
    #[test]
    fn a_hit_validation_compares_racy_reads_and_names_the_first_change() {
        use crate::observed_fs::{EnvObservation, IntegrityEntry, RepositoryRecord};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("BUILD"), b"x").unwrap();
        fs::create_dir(root.join("tree")).unwrap();
        let sha: [u8; 32] = Sha256::digest(b"x").into();
        let tree_state = Ok((FileKind::Dir, key(&root.join("tree"))));
        let recording = Recording {
            observations: vec![(
                root.join("BUILD"),
                observation(
                    Op::Read,
                    Outcome::Read {
                        sha256: sha,
                        key: key(&root.join("BUILD")),
                        racy: true,
                    },
                ),
            )],
            env: vec![(
                "BAZEL_RS_SURELY_UNSET_W5".into(),
                EnvObservation { digest: None },
            )],
            repositories: vec![RepositoryRecord {
                kind: "direct",
                name: "r".into(),
                root: root.join("tree"),
                manifest: None,
                entries: vec![IntegrityEntry {
                    path: root.join("tree"),
                    state: tree_state,
                    racy: false,
                }],
            }],
            ..Recording::default()
        };
        let validated = validate_for_hit(&recording, &Environment::default()).unwrap();
        assert_eq!(validated.checks, 3);
        assert_eq!(validated.content_checks, 1);
        assert!(validated.refresh.is_empty(), "{:?}", validated.refresh);
        fs::write(root.join("BUILD"), b"y").unwrap();
        let error = validate_for_hit(&recording, &Environment::default()).unwrap_err();
        assert!(error.contains("content changed"), "{error}");
        fs::write(root.join("BUILD"), b"x").unwrap();
        // A changed entry (a change within the timestamp granularity keeps
        // the key: such an entry is recorded as racy, see below).
        let mut changed = recording.clone();
        if let Ok((_, key)) = &mut changed.repositories[0].entries[0].state {
            key.size += 1;
        }
        let error = validate_for_hit(&changed, &Environment::default()).unwrap_err();
        assert!(
            error.starts_with("INTEGRITY ") && error.contains("(repository r; recorded d:"),
            "{error}"
        );
        // A racy entry of a tree without a manifest cannot be verified.
        let mut racy = recording.clone();
        racy.repositories[0].entries[0].racy = true;
        let error = validate_for_hit(&racy, &Environment::default()).unwrap_err();
        assert!(error.contains("without a manifest"), "{error}");
        let mut changed = recording.clone();
        changed.env[0].1.digest = Some([0; 32]);
        let error = validate_for_hit(&changed, &Environment::default()).unwrap_err();
        assert_eq!(error, "ENV BAZEL_RS_SURELY_UNSET_W5: value changed");
    }

    /// L2-W5f review F1: ENV digests are checked against the command's
    /// repository environment, the map the full analysis reads — the last
    /// `--repo_env` entry wins, so `--repo_env=X=v --repo_env=X` follows the
    /// client's value (a name an option once set is not "fixed").
    #[test]
    fn environment_digests_follow_the_repository_environment() {
        use crate::observed_fs::EnvObservation;
        use crate::repo_env::{convert, repository_environment};
        let options =
            ["W5X=default", "W5X", "W5_SET=fixed", "=W5_GONE"].map(|v| convert(v).unwrap());
        let client = |value: &str| {
            [("W5X", value), ("W5_GONE", "g")]
                .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        };
        let digest = |value: &str| Some(Sha256::digest(value.as_bytes()).into());
        let recording = Recording {
            env: vec![
                (
                    "W5X".into(),
                    EnvObservation {
                        digest: digest("one"),
                    },
                ),
                (
                    "W5_SET".into(),
                    EnvObservation {
                        digest: digest("fixed"),
                    },
                ),
                ("W5_GONE".into(), EnvObservation { digest: None }),
            ],
            ..Recording::default()
        };
        let one = repository_environment(client("one"), &options, None);
        assert_eq!(
            validate_for_hit(&recording, &Environment::new(&one))
                .unwrap()
                .checks,
            3
        );
        assert_eq!(
            dry_run(&recording, 1, &Environment::new(&one)).mismatches,
            0
        );
        // The client's value changed: the inherited name follows it.
        let two = repository_environment(client("two"), &options, None);
        assert_eq!(
            validate_for_hit(&recording, &Environment::new(&two)).unwrap_err(),
            "ENV W5X: value changed"
        );
        assert_eq!(
            dry_run(&recording, 1, &Environment::new(&two)).mismatches,
            1
        );
        // Without a client value the set value stands again (Inherit keeps it).
        let unset = repository_environment(Vec::new(), &options, None);
        assert_eq!(
            validate_for_hit(&recording, &Environment::new(&unset)).unwrap_err(),
            "ENV W5X: value changed"
        );
    }

    /// On many threads the reported mismatch is still the first failing
    /// check in path order (EXPLAIN names it), whatever thread finds what.
    #[test]
    fn a_parallel_hit_validation_reports_the_first_failing_check() {
        let observations: Vec<(PathBuf, Observation)> = (0..3 * SINGLE_THREAD_CHECKS)
            .map(|index| {
                let outcome = if [2500, 7000, 11000].contains(&index) {
                    Outcome::Kind(FileKind::File)
                } else {
                    Outcome::Error(2)
                };
                (
                    PathBuf::from(format!("/nonexistent-w6/{index:05}")),
                    observation(Op::Stat, outcome),
                )
            })
            .collect();
        let recording = Recording {
            observations,
            ..Recording::default()
        };
        for _ in 0..5 {
            let error = validate_for_hit(&recording, &Environment::default()).unwrap_err();
            assert!(
                error.starts_with("STAT /nonexistent-w6/02500: recorded kind:f"),
                "{error}"
            );
        }
    }

    /// A manifest rewritten since the recording (a later full analysis
    /// refreshed its stat fingerprints) verifies its tree instead of
    /// missing; a tree that no longer matches it still misses, and so does a
    /// changed tree root.
    #[test]
    fn a_rewritten_manifest_verifies_its_tree() {
        use crate::observed_fs::{IntegrityEntry, RepositoryRecord};
        let temp = tempfile::tempdir().unwrap();
        let tree = temp.path().join("trees/abc");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("f"), b"x").unwrap();
        let digest = crate::observed_fs::hex(&Sha256::digest(b"x"));
        let manifest = temp.path().join("manifests/abc.json");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        let publish = |extra: &str| {
            let staged = temp.path().join("manifests/.staged");
            fs::write(
                &staged,
                format!(
                    r#"{{"files": {{"f": {{"directory": false, "sha256": "{digest}"{extra}}}}}}}"#
                ),
            )
            .unwrap();
            fs::rename(&staged, &manifest).unwrap();
        };
        publish("");
        let entry = |path: &Path, kind: FileKind| IntegrityEntry {
            path: path.to_path_buf(),
            state: Ok((kind, key(path))),
            racy: false,
        };
        let recording = Recording {
            repositories: vec![RepositoryRecord {
                kind: "direct",
                name: "r".into(),
                root: tree.clone(),
                manifest: Some(manifest.clone()),
                entries: vec![
                    entry(&manifest, FileKind::File),
                    entry(&tree, FileKind::Dir),
                ],
            }],
            ..Recording::default()
        };
        assert_eq!(
            validate_for_hit(&recording, &Environment::default())
                .unwrap()
                .trees_verified,
            0
        );
        // The refresh: the same content view in a new file.
        publish(r#", "stat": {"dev": 1}"#);
        let validated = validate_for_hit(&recording, &Environment::default()).unwrap();
        assert_eq!(validated.trees_verified, 1);
        // Just written: not settled, nothing to refresh yet.
        assert!(validated.refresh.is_empty(), "{:?}", validated.refresh);
        // The tree no longer matches the manifest: a miss.
        fs::write(tree.join("f"), b"y").unwrap();
        let error = validate_for_hit(&recording, &Environment::default()).unwrap_err();
        assert!(error.contains("does not match its manifest"), "{error}");
        // A changed root is a miss at once (the manifest recorded as it is):
        // another directory in its place (a new inode — timestamps alone
        // may not move within the clock's granularity).
        fs::write(tree.join("f"), b"x").unwrap();
        let mut recording = recording;
        recording.repositories[0].entries[0] = entry(&manifest, FileKind::File);
        fs::rename(&tree, temp.path().join("trees/old")).unwrap();
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("f"), b"x").unwrap();
        let error = validate_for_hit(&recording, &Environment::default()).unwrap_err();
        assert!(
            error.starts_with("INTEGRITY ") && error.contains("trees/abc: lstat changed"),
            "{error}"
        );
    }

    /// L2-W5f review F3: the per-tree policy keeps a tree's directories, so a
    /// file added or deleted anywhere in it is a miss (its directory's key
    /// moved); an in-place edit of a file's bytes is not (the documented
    /// deviation: execution hashes it by its change time).
    #[test]
    fn per_tree_directories_see_added_and_deleted_files() {
        use crate::observed_fs::{IntegrityEntry, RepositoryRecord};
        let temp = tempfile::tempdir().unwrap();
        let tree = temp.path().join("trees/abc");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/f"), b"x").unwrap();
        let entry = |path: &Path| IntegrityEntry {
            path: path.to_path_buf(),
            state: Ok((
                FileKind::of(fs::symlink_metadata(path).unwrap().file_type()),
                key(path),
            )),
            racy: false,
        };
        let full = Recording {
            repositories: vec![RepositoryRecord {
                kind: "direct",
                name: "r".into(),
                root: tree.clone(),
                manifest: None,
                entries: vec![
                    entry(&tree),
                    entry(&tree.join("sub")),
                    entry(&tree.join("sub/f")),
                ],
            }],
            ..Recording::default()
        };
        let recording = Policy::PerTree.select(&full);
        assert_eq!(recording.repositories[0].entries.len(), 2);
        let environment = Environment::default();
        assert!(validate_for_hit(&recording, &environment).is_ok());
        // Past the timestamp granularity: the directory's times move.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(tree.join("sub/f"), b"y").unwrap();
        assert!(validate_for_hit(&recording, &environment).is_ok());
        fs::remove_file(tree.join("sub/f")).unwrap();
        let error = validate_for_hit(&recording, &environment).unwrap_err();
        assert!(
            error.starts_with("INTEGRITY ") && error.contains("abc/sub: lstat changed"),
            "{error}"
        );
    }

    /// The byte order agrees with `Path::cmp` on normalized absolute paths,
    /// and the byte containment test with [`inside`].
    #[test]
    fn the_byte_path_order_is_the_component_order() {
        let paths = [
            "/a",
            "/a/b",
            "/a-c",
            "/a.b",
            "/a/b/c",
            "/a0",
            "/ab",
            "/a/\u{e9}",
            "/b",
            "/a/b-c",
            "/a/b/",
        ];
        for a in paths {
            for b in paths {
                let (pa, pb) = (Path::new(a), Path::new(b));
                if a.ends_with('/') || b.ends_with('/') {
                    continue;
                }
                assert_eq!(
                    path_order(a.as_bytes(), b.as_bytes()),
                    pa.cmp(pb),
                    "{a} vs {b}"
                );
            }
        }
        let mut roots: Vec<&[u8]> = vec![b"/c/trees/a", b"/c/trees/a-x", b"/c/trees/b"];
        roots.sort_by(|a, b| path_order(a, b));
        let paths: Vec<&Path> = roots
            .iter()
            .map(|root| Path::new(std::ffi::OsStr::from_bytes(root)))
            .collect();
        for path in [
            "/c/trees/a",
            "/c/trees/a/f",
            "/c/trees/a-x/f",
            "/c/trees/ab",
            "/c/trees",
            "/c/trees/b/x/y",
            "/d",
        ] {
            assert_eq!(
                inside_bytes(&roots, path.as_bytes()),
                inside(&paths, Path::new(path)),
                "{path}"
            );
        }
    }

    #[test]
    fn refreshed_keys_settle_their_records() {
        use crate::observed_fs::{IntegrityEntry, RepositoryRecord};
        let fresh = StatKey {
            ino: 9,
            ..StatKey::default()
        };
        let mut recording = Recording {
            observations: vec![(
                "/a".into(),
                observation(
                    Op::Read,
                    Outcome::Read {
                        sha256: [1; 32],
                        key: StatKey::default(),
                        racy: true,
                    },
                ),
            )],
            repositories: vec![RepositoryRecord {
                kind: "registry",
                name: "r".into(),
                root: "/t".into(),
                manifest: None,
                entries: vec![IntegrityEntry {
                    path: "/t".into(),
                    state: Ok((FileKind::Dir, StatKey::default())),
                    racy: true,
                }],
            }],
            ..Recording::default()
        };
        apply_refresh(
            &mut recording,
            &[
                Refresh::Observation {
                    index: 0,
                    key: fresh,
                },
                Refresh::Integrity {
                    tree: 0,
                    entry: 0,
                    key: fresh,
                },
            ],
        );
        assert_eq!(
            recording.observations[0].1.outcome,
            Outcome::Read {
                sha256: [1; 32],
                key: fresh,
                racy: false
            }
        );
        assert_eq!(
            recording.repositories[0].entries[0].state,
            Ok((FileKind::Dir, fresh))
        );
        assert!(!recording.repositories[0].entries[0].racy);
    }
}
