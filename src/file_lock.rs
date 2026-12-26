//! Advisory file locks (`flock`) released explicitly.
//!
//! A `flock` belongs to an open file description, not to a descriptor:
//! closing one descriptor does not release it while another descriptor of
//! the same description exists. Every process bazel-rs starts (actions,
//! tests, repository rules, `git`, persistent workers) is forked with a copy
//! of every descriptor open at that moment, in whatever thread holds a
//! lock, and keeps the copies until its exec closes them (every lock file is
//! opened close-on-exec) — under load, a while. A lock released only by
//! closing its descriptor stays held for that while: another process, or
//! another open file description in this one, finds it busy, waits or
//! skips (the flake of `published_trees_are_checked_by_their_directory_stamps`:
//! a forked child's copy of an action lock made the next check's shared
//! lock fail). [`Held`] and [`release`] unlock first (`flock(LOCK_UN)`
//! releases the description's lock whatever copies exist), then close.
//!
//! Locks held until the process ends are left to the exit (or to `run`'s
//! exec, which releases the output base lock on purpose: the descriptor is
//! close-on-exec).

use std::fs::File;
use std::ops::Deref;

/// A locked file, unlocked explicitly when dropped (see the module).
#[derive(Debug)]
pub struct Held(File);

impl Held {
    /// `file`, whose lock the caller holds (or not: unlocking an unlocked
    /// file is harmless). The descriptor must be close-on-exec, so that a
    /// child keeps no copy past its exec.
    pub fn new(file: File) -> Self {
        // Checked in debug builds only (the test suites): release builds
        // rely on std, which opens every file with O_CLOEXEC (and dups with
        // F_DUPFD_CLOEXEC), and on the one rustix open of a lock file
        // passing OFlags::CLOEXEC (crate::action's shared check). No fcntl
        // per lock in release builds.
        debug_assert!(
            close_on_exec(&file),
            "a lock file must be close-on-exec (std's O_CLOEXEC default)"
        );
        Self(file)
    }
}

impl Deref for Held {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Unlock `file` explicitly, then close it (see the module).
pub fn release(file: File) {
    let _ = fs2::FileExt::unlock(&file);
    drop(file);
}

/// Whether `file`'s descriptor is close-on-exec.
pub fn close_on_exec(file: &File) -> bool {
    rustix::io::fcntl_getfd(file).is_ok_and(|flags| flags.contains(rustix::io::FdFlags::CLOEXEC))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs2::FileExt;

    fn lock_file(directory: &std::path::Path) -> File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("a.lock"))
            .unwrap()
    }

    /// A lock is free once its holder drops it (or releases it), although
    /// a child process forked meanwhile still shares the descriptor's open
    /// file description (a `dup` stands in for the inherited copy); closing
    /// alone leaves it held until the copy goes.
    #[test]
    fn locks_are_free_although_a_child_shares_the_descriptor() {
        let directory = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        for way in ["close", "held", "release"] {
            for shared in [false, true] {
                let file = lock_file(directory.path());
                if shared {
                    FileExt::lock_shared(&file).unwrap();
                } else {
                    FileExt::lock_exclusive(&file).unwrap();
                }
                let inherited = file.try_clone().unwrap();
                match way {
                    "close" => drop(file),
                    "held" => drop(Held::new(file)),
                    _ => release(file),
                }
                let other = File::open(directory.path().join("a.lock")).unwrap();
                assert_eq!(
                    FileExt::try_lock_exclusive(&other).is_ok(),
                    way != "close",
                    "{way}, shared {shared}"
                );
                drop(inherited);
                // Once the copy is gone the lock is free in every case.
                let _ = FileExt::unlock(&other);
                assert!(
                    FileExt::try_lock_exclusive(&other).is_ok(),
                    "{way}, shared {shared}"
                );
            }
        }
    }

    /// A real child (not a `dup`): a process forked while the lock is held
    /// keeps its copy until it execs; the explicit release frees the lock
    /// meanwhile. The child is `sleep`, whose descriptors are this
    /// process's at the fork minus the close-on-exec ones: the lock file
    /// is opened without close-on-exec here, so the child keeps its copy
    /// for its whole life, standing in for one that has not exec'd yet.
    #[test]
    fn a_forked_child_never_keeps_a_released_lock() {
        let directory = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let path = directory.path().join("child.lock");
        for explicit in [false, true] {
            let file = lock_file(directory.path());
            std::fs::rename(directory.path().join("a.lock"), &path).unwrap();
            // (std opens close-on-exec: cleared through the descriptor's
            // flags, for this child only — the parent closes it at once.)
            rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
            assert!(!close_on_exec(&file));
            FileExt::lock_exclusive(&file).unwrap();
            // (A test's own child, waited for below; lib.rs allows direct
            // process starts in test modules.)
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            if explicit {
                release(file);
            } else {
                drop(file);
            }
            let other = File::open(&path).unwrap();
            let free = FileExt::try_lock_exclusive(&other).is_ok();
            let _ = child.kill();
            let _ = child.wait();
            assert_eq!(free, explicit, "explicit {explicit}");
        }
    }

    /// Every lock file bazel-rs opens through std is close-on-exec.
    #[test]
    fn std_lock_files_are_close_on_exec() {
        let directory = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        assert!(close_on_exec(&lock_file(directory.path())));
        assert!(close_on_exec(&File::open(directory.path()).unwrap()));
    }
}
