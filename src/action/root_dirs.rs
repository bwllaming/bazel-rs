//! Staging through open directories (P12, docs/HARDLINK_STAGING.md
//! "Staging at scale (P12)").
//!
//! An input staged into a per-action execution root used to be linked,
//! inspected and given its directories by absolute paths:
//! `<cache>/work/<key>-<pid>-<n>/execroot/bazel-out/<config>/bin/...`, often
//! twenty components. On an overlay filesystem (this host; Docker's
//! overlay2, ~/code's CI) the kernel checks every component of every path
//! walked through the overlay's credentials (`ovl_permission`), and before
//! Linux 6.13 that takes a reference on one shared `struct cred`: the walks
//! of all jobs contend on one cache line. Measured here with 8 threads and
//! twelve extra components: a `link` took 85 µs by absolute paths against
//! 22 µs from open directories, an `lstat` 19 µs against 2.7 µs, and the
//! absolute-path version did not scale past two threads.
//!
//! While a thread stages an execution root ([`enter`], kept until the
//! spawn's outputs' directories are made), the directories below the root
//! are opened one component at a time relative to their parent
//! (`O_PATH | O_DIRECTORY | O_NOFOLLOW`; `O_RDONLY` off Linux), the chain
//! of the last one used kept open, and the root's entries are made and
//! inspected relative to them: `mkdirat`, `linkat` from the store's open
//! `cas/` directory, `symlinkat`, `fstatat`, `unlinkat`. The operations,
//! their order and their results are those of the paths' versions; only
//! no component is walked twice. Directories are opened without following
//! a link, so a symlink anywhere in a directory's chain is refused
//! (`expected real directory`, as for its last component before); the
//! paths' versions followed links in the components before the last.
//! Without a descriptor (the open-file budget, crate::fd_budget) or outside
//! a root, the callers use the paths, as before.

use super::*;
use std::ffi::OsString;
use std::os::fd::OwnedFd;

thread_local! {
    /// The execution root this thread stages ([`enter`]).
    static ROOT: std::cell::RefCell<Option<Root>> = const { std::cell::RefCell::new(None) };
}

/// An open directory, one component below the previous one of the chain.
struct Opened {
    name: OsString,
    fd: Arc<OwnedFd>,
    _permit: crate::fd_budget::DirectoryPermit,
}

/// The execution root being staged: its path, its descriptor and the chain
/// of directories below it used last; and, while it is staged, the other
/// directories its staging writes or reads by name (the store `cas/`, the
/// action's candidate directory), opened on first use. Every descriptor
/// holds a permit of the open-file budget (crate::fd_budget::try_directory)
/// and all are closed when the staging ends.
struct Root {
    path: PathBuf,
    fd: Arc<OwnedFd>,
    _permit: crate::fd_budget::DirectoryPermit,
    chain: Vec<Opened>,
    others: Vec<(PathBuf, Arc<OwnedFd>, crate::fd_budget::DirectoryPermit)>,
}

/// [`enter`]'s guard: ends the staging root it set.
pub(super) struct RootGuard {
    set: bool,
}

impl Drop for RootGuard {
    fn drop(&mut self) {
        if self.set {
            ROOT.with(|root| *root.borrow_mut() = None);
        }
    }
}

/// A directory `name` below `parent`, opened without following a link.
fn open_directory(parent: &OwnedFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    #[cfg(target_os = "linux")]
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(parent, name, flags, Mode::empty())
}

/// While the guard lives, this thread stages the execution root `execroot`
/// (an existing real directory) through open directories; when one is set
/// already (an outer scope), nothing changes.
pub(super) fn enter(execroot: &Path) -> RootGuard {
    let set = ROOT.with(|root| {
        let mut root = root.borrow_mut();
        if root.is_some() {
            return false;
        }
        let Some(permit) = crate::fd_budget::try_directory() else {
            return false;
        };
        use rustix::fs::{CWD, Mode, OFlags, openat};
        #[cfg(target_os = "linux")]
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let Ok(fd) = openat(CWD, execroot, flags, Mode::empty()) else {
            return false;
        };
        *root = Some(Root {
            path: execroot.to_path_buf(),
            fd: Arc::new(fd),
            _permit: permit,
            chain: Vec::new(),
            others: Vec::new(),
        });
        true
    });
    RootGuard { set }
}

/// Whether `error` says a component is no real directory (a file or a
/// symlink where a directory was expected).
fn not_a_directory(error: rustix::io::Errno) -> bool {
    error == rustix::io::Errno::NOTDIR || error == rustix::io::Errno::LOOP
}

/// Whether `error` is the descriptor table's exhaustion (the process's or
/// the system's): the caller then uses paths, which need no descriptor.
fn exhausted(error: rustix::io::Errno) -> bool {
    error == rustix::io::Errno::MFILE || error == rustix::io::Errno::NFILE
}

/// The open directory at `relative` below the root (`""`: the root), made
/// first when `create` and missing. `Ok(None)`: no descriptor could be
/// had (the caller uses paths). An error names the directory that failed.
fn directory(
    root: &mut Root,
    relative: &Path,
    create: bool,
) -> Result<Option<Arc<OwnedFd>>, (PathBuf, rustix::io::Errno)> {
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(name) => components.push(name),
            // (Never in a validated destination.)
            _ => return Ok(None),
        }
    }
    let mut kept = 0;
    while kept < root.chain.len()
        && kept < components.len()
        && root.chain[kept].name.as_os_str() == components[kept]
    {
        kept += 1;
    }
    root.chain.truncate(kept);
    for (at, name) in components.iter().enumerate().skip(kept) {
        let Some(permit) = crate::fd_budget::try_directory() else {
            return Ok(None);
        };
        let parent = root.chain.last().map_or(&root.fd, |opened| &opened.fd);
        let failed = |error| {
            let mut path = root.path.clone();
            path.extend(&components[..=at]);
            (path, error)
        };
        let fd = match open_directory(parent, name) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) if create => {
                match rustix::fs::mkdirat(parent, *name, rustix::fs::Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(failed(error)),
                }
                match open_directory(parent, name) {
                    Ok(fd) => fd,
                    Err(error) if exhausted(error) => return Ok(None),
                    Err(error) => return Err(failed(error)),
                }
            }
            Err(error) if exhausted(error) => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        root.chain.push(Opened {
            name: name.to_os_string(),
            fd: Arc::new(fd),
            _permit: permit,
        });
    }
    Ok(Some(Arc::clone(
        root.chain.last().map_or(&root.fd, |opened| &opened.fd),
    )))
}

/// [`ensure_directory`] of `path` when it lies below this thread's staging
/// root: made (and every directory above it below the root) where missing,
/// each found or made a real directory. None: not below the root, or no
/// descriptor (the caller uses the path).
pub(super) fn ensure(path: &Path) -> Option<Result<(), String>> {
    ROOT.with(|root| {
        let mut root = root.borrow_mut();
        let root = root.as_mut()?;
        let relative = path.strip_prefix(&root.path).ok()?;
        match directory(root, relative, true) {
            Ok(Some(_)) => Some(Ok(())),
            Ok(None) => None,
            Err((failed, error)) if not_a_directory(error) => Some(Err(format!(
                "expected real directory: '{}'",
                failed.display()
            ))),
            Err((failed, error)) => Some(Err(io_error(
                "cannot create directory",
                &failed,
                io::Error::from(error),
            ))),
        }
    })
}

/// The open directory holding `path` (below this thread's staging root)
/// and `path`'s name; None when not below the root or without a
/// descriptor. The directory must exist (it is not made).
fn parent_of(path: &Path) -> Option<io::Result<(Arc<OwnedFd>, &OsStr)>> {
    ROOT.with(|root| {
        let mut root = root.borrow_mut();
        let root = root.as_mut()?;
        let relative = path.strip_prefix(&root.path).ok()?;
        let name = relative.file_name()?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        match directory(root, parent, false) {
            Ok(Some(fd)) => Some(Ok((fd, name))),
            Ok(None) => None,
            Err((_, error)) => Some(Err(io::Error::from(error))),
        }
    })
}

/// The directory `directory` (by path, outside the root) opened for the
/// staging on this thread, on first use; None outside a staging or
/// without a descriptor.
pub(super) fn opened(directory: &Path) -> Option<Arc<OwnedFd>> {
    ROOT.with(|root| {
        let mut root = root.borrow_mut();
        let root = root.as_mut()?;
        if let Some((_, fd, _)) = root.others.iter().find(|(path, _, _)| path == directory) {
            return Some(Arc::clone(fd));
        }
        let permit = crate::fd_budget::try_directory()?;
        use rustix::fs::{CWD, Mode, OFlags, openat};
        #[cfg(target_os = "linux")]
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = Arc::new(openat(CWD, directory, flags, Mode::empty()).ok()?);
        root.others
            .push((directory.to_path_buf(), Arc::clone(&fd), permit));
        Some(fd)
    })
}

/// The store directory of the store file `path` (`<cache>/cas/<name>`),
/// opened for this thread's staging ([`opened`]), and the file's name.
pub(super) fn store_of(path: &Path) -> Option<(Arc<OwnedFd>, &OsStr)> {
    let (parent, name) = (path.parent()?, path.file_name()?);
    if parent.file_name() != Some(OsStr::new("cas")) {
        return None;
    }
    Some((opened(parent)?, name))
}

/// Forgets the opened directory `directory` (replaced since it was opened).
pub(super) fn forget(directory: &Path) {
    ROOT.with(|root| {
        if let Some(root) = root.borrow_mut().as_mut() {
            root.others.retain(|(path, _, _)| path != directory);
        }
    });
}

/// The store file `path` opened for reading through this thread's open
/// store directory; None: not a store file (the caller opens the path).
pub(super) fn open_store_file(path: &Path) -> Option<io::Result<fs::File>> {
    let (store, name) = store_of(path)?;
    Some(
        rustix::fs::openat(
            &*store,
            name,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(io::Error::from),
    )
}

/// `link(blob, target)` for the store file `blob` and `target` below this
/// thread's staging root, through the open directories; None: not
/// applicable (the caller links by path).
pub(super) fn link(blob: &Path, target: &Path) -> Option<io::Result<()>> {
    let (store, blob_name) = store_of(blob)?;
    Some(parent_of(target)?.and_then(|(parent, name)| {
        match rustix::fs::linkat(
            &*store,
            blob_name,
            &*parent,
            name,
            rustix::fs::AtFlags::empty(),
        ) {
            // The store directory was replaced since it was opened (a
            // removed cache made again): by path.
            Err(rustix::io::Errno::NOENT) => {
                if let Some(store) = blob.parent() {
                    forget(store);
                }
                fs::hard_link(blob, target)
            }
            Err(error) if exhausted(error) => fs::hard_link(blob, target),
            result => result.map_err(io::Error::from),
        }
    }))
}

/// `lstat(path)` (below this thread's staging root) through its open
/// directory; None: not applicable.
pub(super) fn lstat(path: &Path) -> Option<io::Result<rustix::fs::Stat>> {
    Some(parent_of(path)?.and_then(|(parent, name)| {
        rustix::fs::statat(&*parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)
    }))
}

/// `symlink(text, path)` (below this thread's staging root) through its
/// open directory; None: not applicable.
pub(super) fn symlink(text: &Path, path: &Path) -> Option<io::Result<()>> {
    Some(parent_of(path)?.and_then(|(parent, name)| {
        rustix::fs::symlinkat(text, &*parent, name).map_err(io::Error::from)
    }))
}

/// `unlink(path)` (below this thread's staging root) through its open
/// directory; None: not applicable.
pub(super) fn unlink(path: &Path) -> Option<io::Result<()>> {
    Some(parent_of(path)?.and_then(|(parent, name)| {
        rustix::fs::unlinkat(&*parent, name, rustix::fs::AtFlags::empty()).map_err(io::Error::from)
    }))
}
