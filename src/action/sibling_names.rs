//! Sibling repositories by canonical name next to the trees (B78,
//! docs/REPOSITORY_SIBLING_NAMES.md).
//!
//! A repository file is staged as a link into its published tree
//! ([`super::stage_tree_link`]), so its `realpath` is
//! `<cache>/repositories/<store>/<identity>/<path>`. Genuine's is
//! `<output_base>/external/<canonical name>/<path>`, whose parent holds every
//! repository by canonical name: toolchains_llvm's `cc_wrapper.sh`, run at
//! an absolute path, goes up two directories from its own resolved `bin/` and
//! enters `<llvm repository>/bin/clang` there. Before a spawn runs, every
//! repository it stages as tree links is therefore bound by canonical name
//! in each tree store directory its files live in: `<store>/<name>`, a
//! relative symlink to the tree staged for it. A binding that already names
//! that tree is left alone; another one is replaced atomically; a real entry
//! is never touched. Best effort: a failure leaves the name as it was (the
//! spawn's lookup then fails as before). Names are never inputs, keys or
//! snapshot observations.

use super::StagedFile;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// The repository tree stores below the cache root
/// ([`super::REPOSITORY_TREE_STORES`]), as paths.
const STORES: [&str; 4] = [
    "repositories/trees",
    "repositories/direct/trees",
    "repositories/git/trees",
    "repositories/builtins/trees",
];

/// Names bound (a new link renamed into place) by this process, for
/// `PERF-STAGE`.
pub(super) static BOUND: AtomicU64 = AtomicU64::new(0);

/// The store, identity and tree-relative path of a published tree's file
/// below the cache root `root`.
fn tree_file<'a>(root: &Path, path: &'a Path) -> Option<(&'static str, &'a OsStr, &'a Path)> {
    let relative = path.strip_prefix(root).ok()?;
    STORES.iter().find_map(|store| {
        let below = relative.strip_prefix(store).ok()?;
        let mut components = below.components();
        let Some(Component::Normal(identity)) = components.next() else {
            return None;
        };
        let rest = components.as_path();
        (!rest.as_os_str().is_empty() && hex64(identity.as_bytes()))
            .then_some((*store, identity, rest))
    })
}

/// How a destination names a repository: by an execution path at the top of
/// the execution root (`external/<name>/<rest>`, a source artifact of the
/// repository: no output can lie there), or by a runfiles path
/// (`<x>.runfiles/<name>/<rest>`, `<x>.runfiles/_main/external/<name>/<rest>`),
/// which `root_symlinks`/`symlinks` can also spell for another tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    Runfiles,
    ExecutionPath,
}

/// What a spawn's staged files say about one name: the tree it names, or
/// two trees with the same [`Evidence`] (a conflict that only stronger
/// evidence resolves).
#[derive(Clone, Copy)]
enum Seen<'a> {
    Bound(&'static str, &'a OsStr, Evidence),
    Conflict(Evidence),
}

/// The canonical name of the repository whose file `rest` is staged at
/// `destination`, and how strongly the destination says so ([`Evidence`]);
/// `None` for any other destination (an `actions.symlink` alias below
/// `bazel-out/`, a tree artifact's file, an `external/` deeper in the
/// execution root).
fn repository_name<'a>(destination: &'a Path, rest: &Path) -> Option<(&'a OsStr, Evidence)> {
    if !destination.ends_with(rest) {
        return None;
    }
    let mut base = destination;
    for _ in rest.components() {
        base = base.parent()?;
    }
    let name = base.file_name()?;
    let above = base.parent()?;
    if above == Path::new("external") {
        return Some((name, Evidence::ExecutionPath));
    }
    let runfiles = |directory: &Path| {
        directory
            .file_name()
            .is_some_and(|name| name.as_bytes().ends_with(b".runfiles"))
    };
    if runfiles(above)
        || (above.file_name() == Some(OsStr::new("external"))
            && above.parent().is_some_and(|main| {
                main.file_name() == Some(OsStr::new("_main")) && main.parent().is_some_and(runfiles)
            }))
    {
        return Some((name, Evidence::Runfiles));
    }
    None
}

fn hex64(bytes: &[u8]) -> bool {
    bytes.len() == 64
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Whether `name` may be bound in a tree store directory: a repository name
/// (letters, digits, `.`, `_`, `-`, `+`, `~`; no leading `.`, at most 255
/// bytes) that no store entry can spell (an identity, a registry tree's
/// manifest `<identity>.json`).
fn bindable(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 255
        && !bytes.starts_with(b".")
        && bytes.iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+' | b'~')
        })
        && !hex64(bytes)
        && !bytes.strip_suffix(b".json").is_some_and(hex64)
}

/// The text of the link in store `from` naming the tree `identity` of store
/// `to`: relative, `<identity>` within one store.
fn link_target(from: &str, to: &str, identity: &OsStr) -> PathBuf {
    if from == to {
        return PathBuf::from(identity);
    }
    let mut target = PathBuf::new();
    // Both lie below `repositories/`.
    for _ in 1..Path::new(from).components().count() {
        target.push("..");
    }
    target.push(
        Path::new(to)
            .strip_prefix("repositories")
            .unwrap_or(Path::new(to)),
    );
    target.push(identity);
    target
}

/// The identity of a link: a rebind renames a new link over it.
type LinkId = (u64, i64, i64);

fn link_id(link: &Path) -> Option<LinkId> {
    let stat = rustix::fs::lstat(link).ok()?;
    #[allow(clippy::unnecessary_cast)]
    Some((
        stat.st_ino as u64,
        stat.st_ctime as i64,
        stat.st_ctime_nsec as i64,
    ))
}

/// Bind `name` in the store directory `directory` to `target`: nothing when
/// it links there already; a missing link or one naming something else is
/// replaced by renaming a new link over it; a real entry is left alone.
/// Returns the link's identity once it is seen naming `target` (the same
/// link before and after its text was read), `Err(())` when another process
/// bound it elsewhere meanwhile, `Ok(None)` when it cannot be bound (a real
/// entry, an I/O error: the lookup fails as without names).
fn bind(directory: &Path, name: &OsStr, target: &Path) -> Result<Option<LinkId>, ()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let link = directory.join(name);
    // Called after this process saw the link name `target` (its own
    // rename, or a matching read): a link gone meanwhile was removed by
    // another process (the cache's collection) — contested, so a spawn
    // whose sibling lookup fell back to something else is not persisted
    // (review).
    let confirmed = || -> Result<Option<LinkId>, ()> {
        let Some(before) = link_id(&link) else {
            return Err(());
        };
        match fs::read_link(&link) {
            Ok(current) if current == target => {}
            Ok(_) | Err(_) => return Err(()),
        }
        match link_id(&link) {
            Some(after) if after == before => Ok(Some(before)),
            _ => Err(()),
        }
    };
    match fs::read_link(&link) {
        Ok(current) if current == target => return confirmed(),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        // Not a link (EINVAL): never replaced.
        Err(_) => return Ok(None),
    }
    // The slow path, serialized per name within this process: spawns of one
    // command binding a fresh name at once would otherwise each rename a new
    // link over the other's, and the first would see its link replaced (a
    // new inode with the same text) as a concurrent rebind and not persist
    // its result. Under the lock the link is read again.
    let _stripe = name_stripe(&link)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match fs::read_link(&link) {
        Ok(current) if current == target => return confirmed(),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // A missing name is created in place: another process creating
            // it at the same moment makes ours fail (EEXIST), and its link,
            // if it names the same tree, is taken as is.
            match std::os::unix::fs::symlink(target, &link) {
                Ok(()) => {
                    BOUND.fetch_add(1, Ordering::Relaxed);
                    return confirmed();
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    match fs::read_link(&link) {
                        Ok(current) if current == target => return confirmed(),
                        Ok(_) => {}
                        Err(_) => return Ok(None),
                    }
                }
                Err(_) => return Ok(None),
            }
        }
        Err(_) => return Ok(None),
    }
    for _ in 0..8 {
        // A dotted name: the stores' temporaries, never a tree
        // (crate::action::repository_tree_rest) and swept by the cache's
        // collection when a crashed process left it.
        let temporary = directory.join(format!(
            ".name-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::os::unix::fs::symlink(target, &temporary) {
            Ok(()) => {
                // rename(2) never replaces a directory by a link.
                if fs::rename(&temporary, &link).is_ok() {
                    BOUND.fetch_add(1, Ordering::Relaxed);
                    return confirmed();
                }
                let _ = fs::remove_file(&temporary);
                return Ok(None);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

/// What this command bound each canonical name to (store, identity, how
/// the first spawn named it): one canonical name is one repository in one
/// command, so a later spawn naming another tree under it (an alias
/// spelled as a runfiles path) never rebinds it — except an execution path
/// over a runfiles path.
type CommandNames = HashMap<PathBuf, HashMap<OsString, (&'static str, OsString, Evidence)>>;

/// [`CommandNames`] of this process, by cache root.
fn command_names() -> &'static Mutex<CommandNames> {
    static NAMES: OnceLock<Mutex<CommandNames>> = OnceLock::new();
    NAMES.get_or_init(Default::default)
}

/// A store directory's modification and change times.
type Stamp = ((i64, i64), (i64, i64));

fn stamp(directory: &Path) -> Option<Stamp> {
    let stat = rustix::fs::stat(directory).ok()?;
    #[allow(clippy::unnecessary_cast)]
    Some((
        (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
        (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
    ))
}

/// A change time older than this before the stamp was taken proves that no
/// entry was renamed since, if the stamp is unchanged: a later rename moves
/// it past the file system's coarse clock.
const SETTLED: std::time::Duration = std::time::Duration::from_secs(2);

/// The names a spawn was given (crate::action::stage_inputs): per store
/// directory, its stamp after binding and each bound name's link. A rename
/// of any of them by another command while the spawn runs — a worktree
/// using another tree under that canonical name — means the spawn may have
/// resolved a sibling to that tree: its result must not be persisted
/// ([`Bindings::unchanged`], docs/REPOSITORY_SIBLING_NAMES.md "Concurrent
/// commands").
#[derive(Debug, Default)]
pub(crate) struct Bindings {
    directories: Vec<BoundDirectory>,
    /// A name seen bound elsewhere right after binding it.
    contested: Vec<OsString>,
}

#[derive(Debug)]
struct BoundDirectory {
    path: PathBuf,
    /// The stamp after binding, when settled ([`SETTLED`]).
    settled: Option<Stamp>,
    names: Vec<(OsString, LinkId)>,
}

impl Bindings {
    /// The names rebound since the spawn's binding (none: every sibling it
    /// could resolve by name was the tree it staged). One `stat` per store
    /// directory whose stamp was settled and is unchanged; one `lstat` per
    /// name otherwise.
    pub(crate) fn rebound(&self) -> Vec<&OsStr> {
        let mut rebound: Vec<&OsStr> = self.contested.iter().map(OsString::as_os_str).collect();
        for directory in &self.directories {
            if directory
                .settled
                .is_some_and(|settled| stamp(&directory.path) == Some(settled))
            {
                continue;
            }
            for (name, id) in &directory.names {
                if link_id(&directory.path.join(name)) != Some(*id) {
                    rebound.push(name);
                }
            }
        }
        rebound.sort();
        rebound.dedup();
        rebound
    }

    /// Whether the result of `what` (an action, a test), which ran with
    /// these names, may be persisted (action cache, disk and remote cache,
    /// test results); a warning names the rebound repositories otherwise.
    pub(crate) fn unchanged(&self, what: &str) -> bool {
        let rebound = self.rebound();
        if rebound.is_empty() {
            return true;
        }
        let names: Vec<String> = rebound
            .iter()
            .map(|name| format!("@@{}", name.to_string_lossy()))
            .collect();
        crate::note!(
            "WARNING: {what}: {} bound to another tree by a concurrent command sharing this cache while it ran; its result is used but not cached (docs/REPOSITORY_SIBLING_NAMES.md)",
            names.join(", ")
        );
        REBOUND.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// Spawns whose results were not persisted because a name was rebound, for
/// `PERF-STAGE`.
pub(super) static REBOUND: AtomicU64 = AtomicU64::new(0);

/// The lock serializing this process's binds of the name `link` (64
/// stripes by the link path's hash).
fn name_stripe(link: &Path) -> &'static std::sync::Mutex<()> {
    use std::hash::{Hash, Hasher};
    static STRIPES: std::sync::LazyLock<[std::sync::Mutex<()>; 64]> =
        std::sync::LazyLock::new(|| std::array::from_fn(|_| std::sync::Mutex::new(())));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    link.hash(&mut hasher);
    &STRIPES[(hasher.finish() % 64) as usize]
}

/// Bind every repository `staged` holds as tree links by its canonical name
/// in every tree store directory of those links (below the canonical cache
/// root `root`), to the tree staged for it.
pub(super) fn bind_staged(root: &Path, staged: &[StagedFile]) -> Bindings {
    bind_files(
        root,
        staged
            .iter()
            .filter(|file| file.tree_link.is_some())
            .map(|file| (file.blob.as_path(), file.destination.as_path())),
    )
}

/// [`bind_staged`] for `(tree file, destination)` pairs (a published
/// runfiles tree's entries, `<x>.runfiles/<path>`). A name the pairs give
/// two trees with the same [`Evidence`] is not bound (an execution path wins
/// over a runfiles path), nor one this command bound to another tree
/// ([`command_names`]).
pub(crate) fn bind_files<'a>(
    root: &Path,
    files: impl Iterator<Item = (&'a Path, &'a Path)>,
) -> Bindings {
    let mut names: BTreeMap<&OsStr, Seen> = BTreeMap::new();
    let mut stores = BTreeSet::new();
    // The files of one repository come in a run (staging goes in
    // destination order): the tree root and the destination's base of the
    // run's first file settle the rest of it with two prefix comparisons.
    let mut run: Option<(&[u8], &[u8])> = None;
    for (tree_file_path, destination_path) in files {
        let (blob, destination) = (
            tree_file_path.as_os_str().as_bytes(),
            destination_path.as_os_str().as_bytes(),
        );
        if let Some((tree, base)) = run
            && let (Some(below_tree), Some(below_base)) =
                (blob.strip_prefix(tree), destination.strip_prefix(base))
            && below_tree == below_base
        {
            continue;
        }
        let Some((store, identity, rest)) = tree_file(root, tree_file_path) else {
            continue;
        };
        stores.insert(store);
        let rest_length = rest.as_os_str().len();
        run = (blob.len() > rest_length && destination.len() > rest_length).then(|| {
            (
                &blob[..blob.len() - rest_length],
                &destination[..destination.len() - rest_length],
            )
        });
        let Some((name, evidence)) =
            repository_name(destination_path, rest).filter(|(name, _)| bindable(name))
        else {
            continue;
        };
        names
            .entry(name)
            .and_modify(|seen| match *seen {
                Seen::Bound(_, _, known) if known > evidence => {}
                Seen::Bound(known_store, known_identity, known)
                    if known == evidence && (known_store, known_identity) != (store, identity) =>
                {
                    *seen = Seen::Conflict(evidence);
                }
                Seen::Bound(..) => *seen = Seen::Bound(store, identity, evidence),
                // Two trees at this evidence: only stronger evidence (this
                // spawn's own execution path after two runfiles aliases)
                // names the tree (review: a sticky conflict left a declared
                // sibling unbound and untracked).
                Seen::Conflict(known) if known >= evidence => {}
                Seen::Conflict(_) => *seen = Seen::Bound(store, identity, evidence),
            })
            .or_insert(Seen::Bound(store, identity, evidence));
    }
    let mut chosen = Vec::new();
    {
        let mut names_of = command_names()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let command = names_of.entry(root.to_path_buf()).or_default();
        for (name, seen) in &names {
            let Seen::Bound(store, identity, evidence) = *seen else {
                continue;
            };
            match command.get_mut(*name) {
                Some((known_store, known_identity, known))
                    if (*known_store, known_identity.as_os_str()) == (store, identity) =>
                {
                    *known = (*known).max(evidence);
                }
                Some((_, _, known)) if *known >= evidence => continue,
                _ => {
                    command.insert(
                        name.to_os_string(),
                        (store, identity.to_os_string(), evidence),
                    );
                }
            }
            chosen.push((*name, store, identity));
        }
    }
    let mut bindings = Bindings::default();
    for store in &stores {
        let directory = root.join(store);
        let mut bound = Vec::new();
        for (name, to, identity) in &chosen {
            match bind(&directory, name, &link_target(store, to, identity)) {
                Ok(Some(id)) => bound.push((name.to_os_string(), id)),
                Ok(None) => {}
                Err(()) => bindings.contested.push(name.to_os_string()),
            }
        }
        if bound.is_empty() {
            continue;
        }
        let taken = std::time::SystemTime::now();
        let settled = stamp(&directory).filter(|(_, (seconds, nanos))| {
            let changed = std::time::UNIX_EPOCH
                + std::time::Duration::new(
                    u64::try_from(*seconds).unwrap_or(0),
                    u32::try_from(*nanos).unwrap_or(0),
                );
            taken.duration_since(changed).is_ok_and(|age| age > SETTLED)
        });
        bindings.directories.push(BoundDirectory {
            path: directory,
            settled,
            names: bound,
        });
    }
    bindings
}

/// Before `bazel run` executes from a published runfiles tree `directory`
/// (`<x>.runfiles`, links to their artifacts: a repository file's to its
/// tree file): bind every repository in it by canonical name
/// ([`bind_files`]), as an action's staging does. Each repository directory
/// (`<name>/`, `_main/external/<name>/`) is searched only for its first
/// link into a tree (at most [`RUN_PROBES`] entries), not walked.
pub(crate) fn bind_runfiles_tree(root: &Path, directory: &Path) {
    let Some(base) = directory.file_name().map(Path::new) else {
        return;
    };
    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut repositories: Vec<PathBuf> = Vec::new();
    let list = |relative: &Path| -> Vec<OsString> {
        fs::read_dir(directory.join(relative))
            .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
            .unwrap_or_default()
    };
    for name in list(Path::new("")) {
        if name == "_main" {
            for name in list(Path::new("_main/external")) {
                repositories.push(Path::new("_main/external").join(name));
            }
        } else {
            repositories.push(PathBuf::from(name));
        }
    }
    for repository in repositories {
        let mut pending = vec![repository];
        let mut probes = 0;
        'search: while let Some(relative) = pending.pop() {
            for name in list(&relative) {
                probes += 1;
                if probes > RUN_PROBES {
                    break 'search;
                }
                let path = directory.join(&relative).join(&name);
                let Ok(metadata) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.is_dir() {
                    pending.push(relative.join(&name));
                } else if metadata.file_type().is_symlink()
                    && let Ok(target) = fs::read_link(&path)
                    && tree_file(root, &target).is_some()
                {
                    pairs.push((target, base.join(&relative).join(&name)));
                    break 'search;
                }
            }
        }
    }
    bind_files(
        root,
        pairs
            .iter()
            .map(|(target, destination)| (target.as_path(), destination.as_path())),
    );
}

/// The entries [`bind_runfiles_tree`] inspects per repository at most.
const RUN_PROBES: usize = 256;

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    #[test]
    fn names_come_from_top_level_execution_paths_and_runfiles_only() {
        fn named(destination: &str) -> Option<(&OsStr, Evidence)> {
            repository_name(Path::new(destination), Path::new("bin/clang"))
        }
        let name = named;
        assert_eq!(
            name("external/llvm+/bin/clang"),
            Some((OsStr::new("llvm+"), Evidence::ExecutionPath))
        );
        assert_eq!(
            name("bazel-out/k8/bin/t.runfiles/llvm+/bin/clang"),
            Some((OsStr::new("llvm+"), Evidence::Runfiles))
        );
        assert_eq!(
            name("t.runfiles/_main/external/llvm+/bin/clang"),
            Some((OsStr::new("llvm+"), Evidence::Runfiles))
        );
        // A runfiles alias (root_symlinks) is only a runfiles path.
        assert_eq!(
            name("t.runfiles/alias/bin/clang"),
            Some((OsStr::new("alias"), Evidence::Runfiles))
        );
        // actions.symlink aliases below bazel-out, `external/` deeper in
        // the execution root, `external/` of another runfiles workspace,
        // another file, a bare path.
        assert_eq!(name("bazel-out/k8/bin/external/x+/bin/clang"), None);
        assert_eq!(name("pkg/external/x+/bin/clang"), None);
        assert_eq!(name("t.runfiles/other/external/x+/bin/clang"), None);
        assert_eq!(
            repository_name(
                Path::new("bazel-out/k8/bin/external/x+/py/python3"),
                Path::new("bin/python3")
            ),
            None
        );
        assert_eq!(name("bazel-out/k8/bin/pkg/bin/clang"), None);
        assert_eq!(name("llvm+/bin/clang"), None);
    }

    #[test]
    fn only_repository_names_no_store_entry_can_spell_are_bound() {
        let hex = "a".repeat(64);
        assert!(bindable(OsStr::new(
            "toolchains_llvm++llvm+llvm_toolchain_llvm"
        )));
        assert!(bindable(OsStr::new("bazel_tools")));
        assert!(!bindable(OsStr::new(&hex)));
        assert!(!bindable(OsStr::new(&format!("{hex}.json"))));
        assert!(!bindable(OsStr::new(".stage-1")));
        assert!(!bindable(OsStr::new("#long-1")));
        assert!(!bindable(OsStr::new(&"n".repeat(256))));
    }

    #[test]
    fn link_targets_are_relative_to_the_store_directory() {
        let id = OsStr::new("ab");
        assert_eq!(link_target(STORES[1], STORES[1], id), Path::new("ab"));
        assert_eq!(
            link_target(STORES[1], STORES[0], id),
            Path::new("../../trees/ab")
        );
        assert_eq!(
            link_target(STORES[0], STORES[1], id),
            Path::new("../direct/trees/ab")
        );
        assert_eq!(
            link_target(STORES[3], STORES[2], id),
            Path::new("../../git/trees/ab")
        );
    }

    struct Store {
        _temp: tempfile::TempDir,
        root: PathBuf,
        direct: PathBuf,
        registry: PathBuf,
    }

    impl Store {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            let direct = root.join(STORES[1]);
            let registry = root.join(STORES[0]);
            for (store, n) in [(&direct, 1), (&direct, 2), (&registry, 3)] {
                fs::create_dir_all(store.join(id(n)).join("bin")).unwrap();
            }
            Self {
                _temp: temp,
                root,
                direct,
                registry,
            }
        }

        /// A tree file of the direct store (`n` 1, 2) or the registry (3).
        fn file(&self, n: u8, path: &str) -> PathBuf {
            let store = if n == 3 { &self.registry } else { &self.direct };
            store.join(id(n)).join(path)
        }

        fn bind(&self, files: &[(PathBuf, &str)]) -> Bindings {
            bind_files(
                &self.root,
                files
                    .iter()
                    .map(|(blob, destination)| (blob.as_path(), Path::new(*destination))),
            )
        }

        fn link(&self, name: &str) -> PathBuf {
            fs::read_link(self.direct.join(name)).unwrap()
        }
    }

    #[test]
    fn binding_links_names_to_the_staged_trees_and_never_replaces_directories() {
        let store = Store::new();
        let (direct, registry) = (&store.direct, &store.registry);
        // A real entry under a bindable name stays.
        fs::create_dir(direct.join("busy+")).unwrap();
        // A stale binding is replaced.
        std::os::unix::fs::symlink("zz", direct.join("wrap+")).unwrap();
        let bindings = store.bind(&[
            (store.file(1, "bin/wrapper"), "external/wrap+/bin/wrapper"),
            (store.file(1, "bin/other"), "external/wrap+/bin/other"),
            (store.file(2, "bin/clang"), "t.runfiles/llvm+/bin/clang"),
            (store.file(3, "bin/x"), "external/mod+/bin/x"),
            (store.file(2, "bin/clang"), "external/busy+/bin/clang"),
            // Two trees under one name by execution paths: not bound.
            (store.file(1, "bin/wrapper"), "external/twice+/bin/wrapper"),
            (store.file(2, "bin/clang"), "external/twice+/bin/clang"),
            // An alias of another tree under a runfiles path: the execution
            // path wins.
            (store.file(2, "bin/clang"), "t.runfiles/wrap+/bin/clang"),
        ]);
        assert_eq!(store.link("wrap+"), Path::new(&id(1)));
        assert_eq!(store.link("llvm+"), Path::new(&id(2)));
        assert_eq!(
            store.link("mod+"),
            Path::new(&format!("../../trees/{}", id(3)))
        );
        assert_eq!(
            fs::read_link(registry.join("wrap+")).unwrap(),
            Path::new(&format!("../direct/trees/{}", id(1)))
        );
        assert!(direct.join("busy+").is_dir() && !direct.join("busy+").is_symlink());
        assert!(fs::symlink_metadata(direct.join("twice+")).is_err());
        assert!(direct.join("llvm+/bin").is_dir());
        assert!(registry.join("mod+/bin").is_dir());
        // No temporaries left.
        for store in [direct, registry] {
            assert!(
                fs::read_dir(store)
                    .unwrap()
                    .all(|entry| { !entry.unwrap().file_name().as_bytes().starts_with(b".") })
            );
        }
        assert!(bindings.rebound().is_empty());
    }

    /// Spawns of one command binding a fresh name at once all see their
    /// link (none replaced by another's identical one: no false rebind).
    #[test]
    fn spawns_binding_a_fresh_name_at_once_see_no_rebind() {
        let store = Store::new();
        let target = PathBuf::from(id(1));
        let ids: Vec<_> = std::thread::scope(|scope| {
            (0..16)
                .map(|_| scope.spawn(|| bind(&store.direct, OsStr::new("fresh+"), &target)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        let first = ids[0].unwrap().unwrap();
        assert!(ids.iter().all(|id| id.unwrap() == Some(first)));
        assert_eq!(store.link("fresh+"), target);
    }

    /// Two runfiles paths naming two trees are a conflict that the spawn's
    /// own execution path resolves, though staging (destination order)
    /// puts `bazel-out/…` runfiles before `external/…` (review).
    #[test]
    fn an_execution_path_resolves_a_runfiles_conflict_staged_before_it() {
        let store = Store::new();
        let bindings = store.bind(&[
            (
                store.file(1, "bin/wrapper"),
                "bazel-out/k8-fastbuild/bin/t.runfiles/dup+/bin/wrapper",
            ),
            (
                store.file(2, "bin/clang"),
                "bazel-out/k8-fastbuild/bin/u.runfiles/dup+/bin/clang",
            ),
            (store.file(2, "bin/clang"), "external/dup+/bin/clang"),
        ]);
        assert_eq!(store.link("dup+"), Path::new(&id(2)));
        assert!(bindings.rebound().is_empty());
        // Without the execution path the conflict stays unbound.
        let other = Store::new();
        other.bind(&[
            (
                other.file(1, "bin/wrapper"),
                "bazel-out/k8-fastbuild/bin/t.runfiles/dup+/bin/wrapper",
            ),
            (
                other.file(2, "bin/clang"),
                "bazel-out/k8-fastbuild/bin/u.runfiles/dup+/bin/clang",
            ),
        ]);
        assert!(fs::symlink_metadata(other.direct.join("dup+")).is_err());
    }

    #[test]
    fn one_command_binds_a_name_to_the_first_tree_unless_an_execution_path_corrects_it() {
        let store = Store::new();
        // A runfiles alias first: bound (nothing better is known yet).
        store.bind(&[(store.file(2, "bin/clang"), "t.runfiles/alias+/bin/clang")]);
        assert_eq!(store.link("alias+"), Path::new(&id(2)));
        // Another spawn's runfiles path under that name to another tree:
        // not rebound within the command.
        store.bind(&[(
            store.file(1, "bin/wrapper"),
            "u.runfiles/alias+/bin/wrapper",
        )]);
        assert_eq!(store.link("alias+"), Path::new(&id(2)));
        // The repository's own execution path: rebound.
        store.bind(&[(store.file(1, "bin/wrapper"), "external/alias+/bin/wrapper")]);
        assert_eq!(store.link("alias+"), Path::new(&id(1)));
        // Then never back to a runfiles alias.
        store.bind(&[(store.file(2, "bin/clang"), "v.runfiles/alias+/bin/clang")]);
        assert_eq!(store.link("alias+"), Path::new(&id(1)));
    }

    #[test]
    fn a_name_rebound_while_the_spawn_runs_is_reported() {
        let store = Store::new();
        let bindings = store.bind(&[
            (store.file(1, "bin/wrapper"), "external/wrap+/bin/wrapper"),
            (store.file(2, "bin/clang"), "external/llvm+/bin/clang"),
        ]);
        assert!(bindings.rebound().is_empty());
        assert!(bindings.unchanged("test"));
        // Another command binds llvm+ to its own tree, as `bind` does.
        let temporary = store.direct.join(".name-other");
        std::os::unix::fs::symlink(id(1), &temporary).unwrap();
        fs::rename(&temporary, store.direct.join("llvm+")).unwrap();
        assert_eq!(bindings.rebound(), [OsStr::new("llvm+")]);
        assert!(!bindings.unchanged("test"));
    }
}
