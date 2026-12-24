//! The persistent execution root of standalone spawns (B103,
//! docs/LOCAL_EXECROOT.md).
//!
//! Genuine Bazel 9.3.1 runs a spawn of the `standalone`/`local` strategy
//! (`local = True` genrules, the `local`, `no-sandbox` and `nosandbox` tags,
//! `--spawn_strategy=local`, `--strategy=M=local`, the remote local
//! fallback) in `<output_base>/execroot/_main` itself
//! (LocalSpawnRunner.java:360-369: the working directory is the execution
//! root): a symlink forest of the workspace's top-level entries
//! (SymlinkForest), `external/<repo>` links to the repositories and the real
//! `bazel-out/` output tree. bazel-rs ran such a spawn in a fresh per-action
//! work directory, so a Dockerfile input was itself a symlink (BuildKit's
//! `-f` rejects it), `$PWD` and `realpath` of an input baked into an output
//! named a deleted directory, and undeclared reads (`ruff check src/python`)
//! saw only the staged inputs.
//!
//! Natively the execution root X is `<state>/execroot/_main`
//! (crate::output_tree, docs/INFO.md). [`plant`] prepares it when an
//! executing `build`, `test` or `run` starts its execution phase (not under
//! `--nobuild`: genuine's execution root stays empty then); the executor
//! (crate::action::local_execroot) materializes each standalone spawn's
//! generated inputs, its tools' runfiles and the `external/<repo>` links it
//! needs, and runs the spawn there.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// The execution root of this command's standalone spawns ([`plant`]).
#[derive(Debug)]
pub struct LocalRoot {
    /// `<state>/execroot/_main`, canonical.
    pub x: PathBuf,
    /// `<state>/execroot/.tmp-<pid>`: this process's temporaries (outside
    /// X, on its file system: renamed into place).
    pub temporaries: PathBuf,
    /// The workspace whose top-level entries X links.
    pub workspace: PathBuf,
    next: AtomicU64,
}

impl LocalRoot {
    /// A fresh temporary path in [`LocalRoot::temporaries`].
    pub fn temporary(&self, stem: &str) -> PathBuf {
        self.temporaries.join(format!(
            "{stem}-{}",
            self.next.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// A unique number for this process (`local-spawn-runner.<n>`).
    pub fn unique(&self) -> u64 {
        u64::from(std::process::id()) << 24
            | (self.next.fetch_add(1, Ordering::Relaxed) & 0xff_ffff)
    }
}

static CURRENT: RwLock<Option<Arc<LocalRoot>>> = RwLock::new(None);

/// The execution root standalone spawns run in, once [`plant`] prepared
/// it for this command's execution phase.
pub fn current() -> Option<Arc<LocalRoot>> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `BAZEL_RS_LOCAL_EXECROOT=0`: standalone spawns run in per-action work
/// directories, as before B103 (measurements, an escape hatch).
fn enabled() -> bool {
    std::env::var_os("BAZEL_RS_LOCAL_EXECROOT").is_none_or(|value| value != "0")
}

/// The prefix of the entries a forest never touches: `bazel-out`, the
/// convenience symlinks of the default `--symlink_prefix` and
/// `bazel-rs-out`, the default cache. Genuine's is the product name and a
/// dash whatever `--symlink_prefix` says (ExecutionTool.java:272-277,
/// `getProductName() + "-"`), so a custom prefix's links are planted too.
const KEPT_PREFIX: &str = "bazel-";

/// BlazeOptionHandler.checkCwdInWorkspace (:173-181) and
/// getNotInRealWorkspaceError (:642-654): a workspace whose parent holds
/// DO_NOT_BUILD_HERE is an output base's execution root (its forest links
/// the workspace's MODULE.bazel): the error naming the workspace the
/// marker records.
pub fn output_directory_error(workspace: &Path) -> Option<String> {
    let marker = workspace.parent()?.join(MARKER);
    // snapshot-unrecorded: before any recording, the workspace's own
    // discovery; Path.exists follows links, as genuine's.
    fs::metadata(&marker).ok()?;
    let mut message = "bazel should not be called from a bazel output directory. ".to_owned();
    if let Ok(bytes) = fs::read(&marker) {
        // FileSystemUtils.readContentAsLatin1: one char per byte.
        let text: String = bytes.iter().map(|byte| char::from(*byte)).collect();
        message.push_str(&format!("The pertinent workspace directory is: '{text}'"));
    }
    Some(message)
}

/// `<state>/execroot/DO_NOT_BUILD_HERE`, holding the workspace's path, as
/// genuine writes it into `<output_base>/execroot`: package discovery never
/// descends into an execution root marked so (crate::workspace).
pub const MARKER: &str = "DO_NOT_BUILD_HERE";

/// `local-spawn-runner.<n>`: LocalSpawnRunner.createActionTemp's directory
/// in the execution root (LocalSpawnRunner.java:180-182).
pub const SPAWN_RUNNER_PREFIX: &str = "local-spawn-runner.";

/// Prepare the execution root of `cache`'s workspace for this command's
/// execution phase (ExecutionTool.prepareForExecution ->
/// SymlinkForest.eagerlyPlantSymlinkForestSinglePackagePath):
///
/// * every entry of X not prefixed `bazel-` that is not the link the
///   forest wants goes, without following links
///   (SymlinkForest.deleteTreesBelowNotPrefixed, :112-120); `external/`
///   goes as a whole: its links are planted again as spawns need them,
///   like genuine's lazy planting of the closure's repositories
///   (IncrementalPackageRoots.plantSingleSymlinkForPackage);
/// * each top-level entry of the workspace (dotfiles and `.git` included)
///   is linked, except `bazel-*`, `external` and the entries ignored by
///   `.bazelignore` or REPO.bazel `ignore_directories()`
///   (SymlinkForest.symlinkShouldBePlanted, :431-443); links already in
///   place stay (planted by difference);
/// * temporaries of dead processes are swept and this process's own
///   directory is made.
///
/// Never fails the command: a failure is reported and standalone spawns
/// then run in per-action work directories.
pub fn plant(cache: &Path) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = None;
    crate::action::reset_local_execroot();
    let Some(workspace) = crate::worktree::workspace() else {
        return;
    };
    // X is the workspace's one execution root: only the command holding
    // the output base lock exclusively may plant and use it (a command
    // that started before its cache existed takes the lock now). One that
    // finds another command holding it leaves X alone altogether, its
    // output tree too (crate::output_tree::publish): that command's
    // standalone spawns may be running there. Asked whether X is enabled
    // or not: the output tree is written either way.
    match crate::output_base::try_exclusive(&crate::worktree::state_directory(cache), "build") {
        Ok(()) => {}
        Err(crate::output_base::LockError::Held) => {
            crate::note!(
                "bazel-rs: warning: the output base lock is not held (another command holds it): standalone spawns run in per-action directories"
            );
            return;
        }
        Err(crate::output_base::LockError::Io(error)) => {
            if enabled() {
                crate::note!(
                    "bazel-rs: warning: the output base lock is not held (it cannot be taken: {error}): standalone spawns run in per-action directories"
                );
            }
            return;
        }
    }
    if !enabled() {
        return;
    }
    match plant_at(cache, workspace) {
        Ok(Some(root)) => {
            *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(root));
        }
        Ok(None) => {}
        Err(error) => crate::note!(
            "bazel-rs: warning: cannot prepare the execution root (standalone spawns run in per-action directories): {error}"
        ),
    }
}

fn plant_at(cache: &Path, workspace: &Path) -> Result<Option<LocalRoot>, String> {
    let state = crate::worktree::state_directory(cache);
    fs::create_dir_all(&state).map_err(|e| io("cannot create", &state, &e))?;
    let state = fs::canonicalize(&state).map_err(|e| io("cannot resolve", &state, &e))?;
    // `<state>/execroot` and X must be real directories of their own:
    // planting deletes X's entries, never through a link.
    let execroot = state.join("execroot");
    let x = execroot.join(crate::output_tree::MAIN_DIRECTORY);
    for directory in [&execroot, &x] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "'{}' is not a directory (a link or a file)",
                    directory.display()
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir(directory).map_err(|e| io("cannot create", directory, &e))?;
            }
            Err(error) => return Err(io("cannot inspect", directory, &error)),
        }
    }
    if fs::canonicalize(&x).ok().as_deref() != Some(x.as_path()) {
        return Err(format!("'{}' does not resolve to itself", x.display()));
    }
    // Nothing of the workspace may lie at or below X, and X may lie in the
    // workspace only inside the cache (`bazel-rs-out`, a `--cache-dir`
    // there), never as a workspace directory of its own (an
    // `--output_base` inside or equal to the workspace).
    let workspace_resolved =
        fs::canonicalize(workspace).map_err(|e| io("cannot resolve", workspace, &e))?;
    let cache_resolved = fs::canonicalize(cache).map_err(|e| io("cannot resolve", cache, &e))?;
    if workspace_resolved.starts_with(&x)
        || (x.starts_with(&workspace_resolved) && !x.starts_with(&cache_resolved))
    {
        return Err(format!(
            "the execution root '{}' lies inside the workspace '{}' outside the cache",
            x.display(),
            workspace_resolved.display()
        ));
    }
    // Outputs are published from X into the cache by rename and hardlink:
    // an output base on another file system keeps per-action directories.
    let device = |path: &Path| fs::metadata(path).map(|metadata| metadata.dev()).ok();
    if device(&x).is_none() || device(&x) != device(cache) {
        return Ok(None);
    }
    let parent = x
        .parent()
        .ok_or_else(|| format!("{} has no parent", x.display()))?
        .to_path_buf();
    let marker = parent.join(MARKER);
    let text = workspace.as_os_str().as_bytes();
    if fs::read(&marker).ok().as_deref() != Some(text) {
        fs::write(&marker, text).map_err(|e| io("cannot write", &marker, &e))?;
    }
    sweep_temporaries(&parent);
    let temporaries = parent.join(format!(".tmp-{}", std::process::id()));
    if let Err((path, error)) = crate::output_base::remove_tree(&temporaries) {
        return Err(io("cannot remove", &path, &error));
    }
    fs::create_dir(&temporaries).map_err(|e| io("cannot create", &temporaries, &e))?;
    let ignored = ignored(workspace);
    let mut wanted: Vec<(OsString, PathBuf)> = Vec::new();
    let entries = fs::read_dir(workspace).map_err(|e| io("cannot list", workspace, &e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io("cannot list", workspace, &e))?;
        let name = entry.file_name();
        if should_plant(&name, &ignored) {
            wanted.push((name.clone(), workspace.join(&name)));
        }
    }
    wanted.sort();
    let entries = fs::read_dir(&x).map_err(|e| io("cannot list", &x, &e))?;
    let mut present: Vec<OsString> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io("cannot list", &x, &e))?;
        let name = entry.file_name();
        if name.as_bytes().starts_with(KEPT_PREFIX.as_bytes()) {
            continue;
        }
        let path = x.join(&name);
        let keep = wanted
            .binary_search_by(|(wanted, _)| wanted.as_os_str().cmp(name.as_os_str()))
            .ok()
            .is_some_and(|index| {
                entry.file_type().is_ok_and(|kind| kind.is_symlink())
                    && fs::read_link(&path).is_ok_and(|text| text == wanted[index].1)
            });
        if keep {
            present.push(name);
            continue;
        }
        crate::output_base::remove_tree(&path)
            .map_err(|(path, e)| io("cannot remove", &path, &e))?;
    }
    for (name, target) in &wanted {
        if present.contains(name) {
            continue;
        }
        let link = x.join(name);
        std::os::unix::fs::symlink(target, &link).map_err(|e| io("cannot link", &link, &e))?;
    }
    Ok(Some(LocalRoot {
        x,
        temporaries,
        workspace: workspace.to_path_buf(),
        next: AtomicU64::new(0),
    }))
}

/// Whether the forest links the workspace's top-level entry `name`
/// (SymlinkForest.symlinkShouldBePlanted).
fn should_plant(name: &OsStr, ignored: &crate::ignored::IgnoredSubdirectories) -> bool {
    let bytes = name.as_bytes();
    !bytes.starts_with(KEPT_PREFIX.as_bytes())
        && bytes != b"external"
        && name
            .to_str()
            .is_none_or(|name| ignored.matching_entry(name).is_none())
}

/// The main repository's ignored subdirectories (`.bazelignore`, REPO.bazel
/// `ignore_directories()`), read outside any recording (the execution
/// phase; a snapshot hit has no repository set). An unreadable one ignores
/// nothing (loading reported it).
fn ignored(workspace: &Path) -> crate::ignored::IgnoredSubdirectories {
    let (result, _) = crate::observed_fs::capture_detached(|| {
        let repositories = Arc::new(crate::repository::RepositorySet::new(
            workspace.to_path_buf(),
        ));
        crate::ignored::for_repository(&repositories, "")
    });
    result.unwrap_or_default()
}

/// Remove the temporaries (`.tmp-<pid>`) of processes that are gone; this
/// process's own name is made again by its caller.
fn sweep_temporaries(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".tmp-"))
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != own && !crate::platform::process_exists(pid) {
            let _ = crate::output_base::remove_tree(&entry.path());
        }
    }
}

/// The end of the command's execution phase: this process's temporaries
/// go (a killed process's are swept by the next [`plant`]).
pub fn finish() {
    let root = CURRENT.write().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(root) = root {
        let _ = crate::output_base::remove_tree(&root.temporaries);
    }
}

/// `X/local-spawn-runner.<n>/` with its `work/` directory, as
/// LocalSpawnRunner makes it in the execution root for each running spawn
/// (createActionTemp, LocalSpawnRunner.java:360-364), removed when dropped
/// (`tmpDir.deleteTree()`, :473).
pub struct SpawnRunnerDirectory(PathBuf);

impl SpawnRunnerDirectory {
    pub fn create(root: &LocalRoot) -> Self {
        let path = root
            .x
            .join(format!("{SPAWN_RUNNER_PREFIX}{}", root.unique()));
        let _ = fs::create_dir(&path).and_then(|()| fs::create_dir(path.join("work")));
        Self(path)
    }
}

impl Drop for SpawnRunnerDirectory {
    fn drop(&mut self) {
        let _ = crate::output_base::remove_tree(&self.0);
    }
}

fn io(what: &str, path: &Path, error: &std::io::Error) -> String {
    if error.kind() == ErrorKind::NotFound {
        format!("{what} '{}': not found", path.display())
    } else {
        format!("{what} '{}': {error}", path.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::fs::symlink;

    fn fixture() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("execroot-")
            .tempdir()
            .unwrap()
    }

    /// The forest links every top-level entry but `bazel-*`, `external`
    /// and ignored ones, keeps links already in place and `bazel-*`
    /// entries, and removes everything else without following links.
    #[test]
    fn the_forest_is_planted_by_difference_without_following_links() {
        let temp = fixture();
        let workspace = temp.path().join("ws");
        let cache = temp.path().join("cache");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::create_dir_all(workspace.join("ignored")).unwrap();
        fs::create_dir_all(workspace.join("external")).unwrap();
        fs::create_dir_all(workspace.join("bazel-rs-out")).unwrap();
        fs::write(workspace.join(".dotfile"), "d").unwrap();
        fs::write(workspace.join("src/a.txt"), "a").unwrap();
        fs::write(workspace.join(".bazelignore"), "ignored\n").unwrap();
        fs::create_dir_all(&cache).unwrap();
        let x = crate::output_tree::execution_root_below(&cache);
        fs::create_dir_all(x.join("bazel-out/k8/bin")).unwrap();
        fs::write(x.join("bazel-out/k8/bin/out"), "o").unwrap();
        // A stale directory holding a link into the workspace: removed,
        // never followed.
        fs::create_dir_all(x.join("stale")).unwrap();
        symlink(workspace.join("src"), x.join("stale/src")).unwrap();
        symlink("/nonexistent", x.join("dangling")).unwrap();
        let root = plant_at(&cache, &workspace).unwrap().unwrap();
        let x = root.x.clone();
        let mut names: Vec<String> = fs::read_dir(&x)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".bazelignore", ".dotfile", "bazel-out", "src"]);
        assert_eq!(fs::read_link(x.join("src")).unwrap(), workspace.join("src"));
        assert_eq!(
            fs::read_to_string(workspace.join("src/a.txt")).unwrap(),
            "a"
        );
        assert_eq!(
            fs::read_to_string(x.join("bazel-out/k8/bin/out")).unwrap(),
            "o"
        );
        // Again: the links stay (same inode).
        let before = fs::symlink_metadata(x.join("src")).unwrap().ino();
        plant_at(&cache, &workspace).unwrap().unwrap();
        assert_eq!(fs::symlink_metadata(x.join("src")).unwrap().ino(), before);
        // A link with another target is replaced.
        fs::remove_file(x.join("src")).unwrap();
        symlink(temp.path(), x.join("src")).unwrap();
        plant_at(&cache, &workspace).unwrap().unwrap();
        assert_eq!(fs::read_link(x.join("src")).unwrap(), workspace.join("src"));
        assert!(root.temporaries.is_dir());
    }

    /// Temporaries of a process that is gone are swept; a live process's
    /// stay.
    #[test]
    fn temporaries_of_dead_processes_are_swept() {
        let temp = fixture();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let mut live = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        for pid in [dead, live.id()] {
            let directory = temp.path().join(format!(".tmp-{pid}"));
            fs::create_dir_all(directory.join("sub")).unwrap();
            fs::set_permissions(directory.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        }
        sweep_temporaries(temp.path());
        assert!(!temp.path().join(format!(".tmp-{dead}")).exists());
        assert!(temp.path().join(format!(".tmp-{}", live.id())).exists());
        live.kill().unwrap();
        live.wait().unwrap();
        let _ = crate::output_base::remove_tree(&temp.path().join(format!(".tmp-{}", live.id())));
    }
}
