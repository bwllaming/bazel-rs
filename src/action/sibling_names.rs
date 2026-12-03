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
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
        (!rest.as_os_str().is_empty() && !identity.as_bytes().starts_with(b"."))
            .then_some((*store, identity, rest))
    })
}

/// The canonical name of the repository whose file `rest` is staged at
/// `destination`: the component before `rest` when that lies below an
/// `external` directory (an execution path, `external/<name>/<rest>`) or a
/// runfiles directory (`<x>.runfiles/<name>/<rest>`); `None` for any other
/// destination (an `actions.symlink` alias, a tree artifact's file).
fn repository_name<'a>(destination: &'a Path, rest: &Path) -> Option<&'a OsStr> {
    if !destination.ends_with(rest) {
        return None;
    }
    let mut base = destination;
    for _ in rest.components() {
        base = base.parent()?;
    }
    let name = base.file_name()?;
    let parent = base.parent()?.file_name()?;
    (parent == "external" || parent.as_bytes().ends_with(b".runfiles")).then_some(name)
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

/// Bind `name` in the store directory `directory` to `target`: nothing when
/// it links there already; a missing link or one naming something else is
/// replaced by renaming a new link over it; a real entry is left alone.
fn bind(directory: &Path, name: &OsStr, target: &Path) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let link = directory.join(name);
    match fs::read_link(&link) {
        Ok(current) if current == target => return,
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        // Not a link (EINVAL): never replaced.
        Err(_) => return,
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
                } else {
                    let _ = fs::remove_file(&temporary);
                }
                return;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
}

/// Bind every repository `staged` holds as tree links by its canonical name
/// in every tree store directory of those links (below the canonical cache
/// root `root`), to the tree staged for it. A name staged from two trees is
/// not bound.
pub(super) fn bind_staged(root: &Path, staged: &[StagedFile]) {
    let mut names: BTreeMap<&OsStr, Option<(&'static str, &OsStr)>> = BTreeMap::new();
    let mut stores = BTreeSet::new();
    // The files of one repository come in a run (staging goes in
    // destination order): the tree root and the destination's base of the
    // run's first file settle the rest of it with two prefix comparisons.
    let mut run: Option<(&[u8], &[u8])> = None;
    for file in staged {
        if file.tree_link.is_none() {
            continue;
        }
        let (blob, destination) = (
            file.blob.as_os_str().as_bytes(),
            file.destination.as_os_str().as_bytes(),
        );
        if let Some((tree, base)) = run
            && let (Some(below_tree), Some(below_base)) =
                (blob.strip_prefix(tree), destination.strip_prefix(base))
            && below_tree == below_base
        {
            continue;
        }
        let Some((store, identity, rest)) = tree_file(root, &file.blob) else {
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
        let Some(name) = repository_name(&file.destination, rest).filter(|name| bindable(name))
        else {
            continue;
        };
        names
            .entry(name)
            .and_modify(|bound| {
                if *bound != Some((store, identity)) {
                    *bound = None;
                }
            })
            .or_insert(Some((store, identity)));
    }
    for store in &stores {
        let directory = root.join(store);
        for (name, tree) in &names {
            if let Some((to, identity)) = tree {
                bind(&directory, name, &link_target(store, to, identity));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_execution_paths_and_runfiles_only() {
        let rest = Path::new("bin/clang");
        assert_eq!(
            repository_name(Path::new("external/llvm+/bin/clang"), rest),
            Some(OsStr::new("llvm+"))
        );
        assert_eq!(
            repository_name(
                Path::new("bazel-out/k8/bin/t.runfiles/llvm+/bin/clang"),
                rest
            ),
            Some(OsStr::new("llvm+"))
        );
        assert_eq!(
            repository_name(Path::new("t.runfiles/_main/external/llvm+/bin/clang"), rest),
            Some(OsStr::new("llvm+"))
        );
        // An alias below bazel-out, another file, a bare path.
        assert_eq!(
            repository_name(
                Path::new("bazel-out/k8/bin/external/x+/py/python3"),
                Path::new("bin/python3")
            ),
            None
        );
        assert_eq!(
            repository_name(Path::new("bazel-out/k8/bin/pkg/bin/clang"), rest),
            None
        );
        assert_eq!(repository_name(Path::new("llvm+/bin/clang"), rest), None);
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

    #[test]
    fn binding_links_names_to_the_staged_trees_and_never_replaces_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let direct = root.join(STORES[1]);
        let registry = root.join(STORES[0]);
        for (store, id) in [(&direct, "a1"), (&direct, "b2"), (&registry, "c3")] {
            fs::create_dir_all(store.join(id).join("bin")).unwrap();
        }
        let file = |blob: PathBuf, destination: &str| StagedFile {
            destination: PathBuf::from(destination),
            blob,
            state: super::super::InodeState {
                inode: 0,
                size: 0,
                mtime: (0, 0),
                mode: 0,
            },
            tree_link: Some(super::super::Sha256Digest([0; 32])),
            ctime: (0, 0),
            tree_directory: None,
        };
        // A real entry under a bindable name stays.
        fs::create_dir(direct.join("busy+")).unwrap();
        // A stale binding is replaced.
        std::os::unix::fs::symlink("zz", direct.join("wrap+")).unwrap();
        let staged = vec![
            file(direct.join("a1/bin/wrapper"), "external/wrap+/bin/wrapper"),
            file(direct.join("a1/bin/other"), "external/wrap+/bin/other"),
            file(direct.join("b2/bin/clang"), "t.runfiles/llvm+/bin/clang"),
            file(registry.join("c3/bin/x"), "external/mod+/bin/x"),
            file(direct.join("b2/bin/clang"), "external/busy+/bin/clang"),
            // Two trees under one name: not bound.
            file(direct.join("a1/bin/wrapper"), "external/twice+/bin/wrapper"),
            file(direct.join("b2/bin/clang"), "external/twice+/bin/clang"),
        ];
        bind_staged(root, &staged);
        assert_eq!(
            fs::read_link(direct.join("wrap+")).unwrap(),
            Path::new("a1")
        );
        assert_eq!(
            fs::read_link(direct.join("llvm+")).unwrap(),
            Path::new("b2")
        );
        assert_eq!(
            fs::read_link(direct.join("mod+")).unwrap(),
            Path::new("../../trees/c3")
        );
        assert_eq!(
            fs::read_link(registry.join("wrap+")).unwrap(),
            Path::new("../direct/trees/a1")
        );
        assert!(direct.join("busy+").is_dir() && !direct.join("busy+").is_symlink());
        assert!(fs::symlink_metadata(direct.join("twice+")).is_err());
        assert!(direct.join("llvm+/bin").is_dir());
        assert!(registry.join("mod+/bin").is_dir());
        // No temporaries left.
        for store in [&direct, &registry] {
            assert!(
                fs::read_dir(store)
                    .unwrap()
                    .all(|entry| { !entry.unwrap().file_name().as_bytes().starts_with(b".") })
            );
        }
    }
}
