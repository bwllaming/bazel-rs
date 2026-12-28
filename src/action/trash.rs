//! Asynchronous removal of execution-root trees (P12), as genuine's
//! sandboxes remove theirs: `--experimental_sandbox_async_tree_delete_idle_threads`
//! (default 4; SandboxOptions.java:294-307) makes SandboxHelpers.cleanExisting
//! and the sandbox's deletion hand every tree to an AsynchronousTreeDeleter,
//! which moves it into a trash directory and deletes it on one background
//! thread while a command runs, on more once it is idle; a server shutdown
//! waits for pending deletions.
//!
//! Here: while a scheduler executes a graph on a cache (reuse::StashScope),
//! a reused execution root's subtree that no input needs (reuse::reconcile)
//! is renamed into `<cache>/work/trash-<pid>-<n>` and an execution root that
//! is not stashed goes as a whole; one background thread removes them. The
//! end of the cache's last scope removes what is left on up to eight
//! threads and waits for the background thread, so a command still leaves
//! nothing in `work/`. A trash directory a killed process leaves behind is
//! swept like its work directories (crate::action `sweep_work`, the owner
//! file's lock) and by the cache's collection (docs/CACHE_GC.md). Nothing
//! reaches a trash directory but trees no action uses any more: a renamed
//! subtree was already outside every input of the root it left (and the
//! rename takes it out of the root before the spawn starts); a work
//! directory is dropped after its action ended. Without a scope (no
//! scheduler, `BAZEL_RS_ASYNC_TREE_DELETE=0`) trees are removed at once,
//! as before.

use super::*;
use std::collections::VecDeque;
use std::sync::Condvar;

struct State {
    /// Trees waiting for removal, each with its cache root.
    queue: VecDeque<(PathBuf, PathBuf)>,
    /// Per cache root: its trees queued or being removed.
    pending: FxHashMap<PathBuf, usize>,
    /// Background threads running (at most one).
    background: usize,
}

struct Trash {
    state: Mutex<State>,
    /// Signalled whenever a removal ends.
    changed: Condvar,
}

fn trash() -> &'static Trash {
    static TRASH: OnceLock<Trash> = OnceLock::new();
    TRASH.get_or_init(|| Trash {
        state: Mutex::new(State {
            queue: VecDeque::new(),
            pending: FxHashMap::default(),
            background: 0,
        }),
        changed: Condvar::new(),
    })
}

/// Trees moved to the trash and removed in the background (`PERF-STAGE
/// reuse`): renamed subtrees, whole work directories, removed by the
/// background thread, removed while draining.
pub(super) static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Whether trees of `cache_root` go to the trash: a scheduler is executing a
/// graph there (its scope's end drains the trash) and
/// `BAZEL_RS_ASYNC_TREE_DELETE` is not `0`.
fn active(cache_root: &Path) -> bool {
    static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // snapshot-unrecorded: an execution switch; what an action sees is the same either way.
        std::env::var_os("BAZEL_RS_ASYNC_TREE_DELETE").is_some_and(|value| value == "0")
    });
    !*OFF && reuse::in_scope(cache_root)
}

/// A new trash path in the work directory `work` (`<cache>/work`).
fn trash_path(work: &Path) -> PathBuf {
    work.join(format!(
        "trash-{}-{}",
        std::process::id(),
        NEXT_WORK.fetch_add(1, Ordering::Relaxed)
    ))
}

/// The cache root of the work directory parent `work` (`<cache>/work`).
fn cache_of(work: &Path) -> Option<&Path> {
    (work.file_name() == Some(OsStr::new("work")))
        .then(|| work.parent())
        .flatten()
}

/// Remove the directory `path`, a subtree of an execution root below the
/// cache's work directory `work` (`<cache>/work`) that no action uses any
/// more: renamed into the trash and removed in the background while the
/// trash is active, else (or when it cannot be moved) at once. A directory
/// without write permission (a sandboxed spawn's read-only tree input
/// without files, B105; a directory a process left read-only), whose `..`
/// a rename must rewrite, is made writable for its owner first, never
/// through a link (B112).
pub(super) fn delete_tree(path: &Path, work: &Path) -> io::Result<()> {
    if let Some(cache) = cache_of(work).filter(|cache| active(cache)) {
        let moved = trash_path(work);
        let renamed = fs::rename(path, &moved).or_else(|error| {
            if error.kind() != io::ErrorKind::PermissionDenied {
                return Err(error);
            }
            owner_writable_directory(path)?;
            fs::rename(path, &moved)
        });
        if renamed.is_ok() {
            COUNTS[0].fetch_add(1, Ordering::Relaxed);
            if !enqueue(cache, moved.clone()) {
                return remove_directory(&moved);
            }
            return Ok(());
        }
    }
    remove_directory(path)
}

/// Remove the work directory `path` (`<cache>/work/<key>-<pid>-<n>`) of an
/// action that ended: in the background while the trash is active, else at
/// once.
pub(super) fn delete_work(path: &Path) -> io::Result<()> {
    if let Some(cache) = path
        .parent()
        .and_then(cache_of)
        .filter(|cache| active(cache))
        && enqueue(cache, path.to_path_buf())
    {
        COUNTS[1].fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    remove_directory(path)
}

/// Queue `path` of cache `cache` for the background thread (started when
/// none runs); false when the cache's last scope ended meanwhile (checked
/// under the trash's lock, which the scope's end takes after it ended:
/// whatever is queued before, its drain removes), and the caller removes
/// it.
fn enqueue(cache: &Path, path: PathBuf) -> bool {
    let trash = trash();
    let mut state = trash.state.lock().unwrap_or_else(|e| e.into_inner());
    if !reuse::in_scope(cache) {
        return false;
    }
    state.queue.push_back((cache.to_path_buf(), path));
    *state.pending.entry(cache.to_path_buf()).or_default() += 1;
    if state.background == 0 {
        let started = std::thread::Builder::new()
            .name("tree-deleter".into())
            .spawn(background);
        if started.is_ok() {
            state.background += 1;
        }
        // (Not started: the drain at the scope's end removes it.)
    }
    true
}

/// The background thread: removes queued trees until the queue is empty.
fn background() {
    while remove_next(None) {}
}

/// Remove the next queued tree (`only`: of that cache; `None`: the
/// background thread, any); false when there is none (and, for the
/// background thread, its end recorded).
fn remove_next(only: Option<&Path>) -> bool {
    let trash = trash();
    let (cache, path) = {
        let mut state = trash.state.lock().unwrap_or_else(|e| e.into_inner());
        let next = match only {
            None => state.queue.pop_front(),
            Some(only) => state
                .queue
                .iter()
                .position(|(cache, _)| cache == only)
                .and_then(|at| state.queue.remove(at)),
        };
        match next {
            Some(next) => next,
            None => {
                if only.is_none() {
                    state.background -= 1;
                }
                return false;
            }
        }
    };
    let _ = remove_directory(&path);
    COUNTS[if only.is_none() { 2 } else { 3 }].fetch_add(1, Ordering::Relaxed);
    let mut state = trash.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(count) = state.pending.get_mut(&cache) {
        *count -= 1;
        if *count == 0 {
            state.pending.remove(&cache);
        }
    }
    trash.changed.notify_all();
    true
}

/// Remove `paths` and every queued tree of `cache` on up to eight threads,
/// and wait until none of its trees is being removed by the background
/// thread either (the end of the cache's last scope: genuine ramps its
/// deleter up once the server is idle and waits for it at shutdown).
pub(super) fn drain(cache: &Path, paths: Vec<PathBuf>) {
    let trash = trash();
    let queued = {
        let mut state = trash.state.lock().unwrap_or_else(|e| e.into_inner());
        *state.pending.entry(cache.to_path_buf()).or_default() += paths.len();
        state
            .queue
            .extend(paths.into_iter().map(|path| (cache.to_path_buf(), path)));
        state.pending.get(cache).copied().unwrap_or(0)
    };
    let threads = queued.min(
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8),
    );
    std::thread::scope(|scope| {
        for _ in 1..threads {
            let _ = std::thread::Builder::new()
                .name("tree-deleter".into())
                .spawn_scoped(scope, || while remove_next(Some(cache)) {});
        }
        while remove_next(Some(cache)) {}
    });
    let mut state = trash.state.lock().unwrap_or_else(|e| e.into_inner());
    while state.pending.get(cache).is_some_and(|count| *count > 0) {
        state = trash.changed.wait(state).unwrap_or_else(|e| e.into_inner());
    }
}
