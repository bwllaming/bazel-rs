//! Python bytecode compiled into an interpreter tree when the repository
//! store publishes it (docs/PYTHON_BYTECODE.md, P9 option a2).
//!
//! The store seals every published tree, so CPython cannot write the
//! `__pycache__` files it would leave in genuine's writable
//! `external/<repo>` and compiles every module it imports in every process
//! (rules_python 1.9 / Python 3.13: 20 startups 6.0 s against genuine's
//! 1.5 s). Before a freshly executed tree is sealed, [`detect`] looks for a
//! CPython installation the host can run in it (rules_python's
//! `python_repository` layout: `bin/python3.N` beside `lib/python3.N/os.py`)
//! and [`compile`] runs that interpreter over `lib/python3.N`, writing the
//! bytecode CPython itself would write on first import: `py_compile` with
//! the interpreter's default invalidation mode (timestamp-based without
//! `SOURCE_DATE_EPOCH`, which the clean environment never has). The pyc
//! headers record the sources' mtimes and sizes as the tree has them (the
//! archive's entry times, B99) and the tree is never written again, so the
//! runtime's check holds.
//!
//! The store records what this module wrote as *derived* manifest entries
//! (crate::repository_store `Entry::derived`): outside the tree's identity
//! (bytecode is not reproducible byte for byte: marshal's reference flags),
//! verified like every other entry, and never uploaded to the remote
//! repository contents cache.
//!
//! Everything here is best effort: no interpreter, one the host cannot run,
//! a failure, a timeout or anything written that is not the expected
//! bytecode leaves the tree as the repository produced it (the extra
//! entries are removed) and the tree is published without bytecode, as
//! before. Only a change to an entry the repository produced is an error:
//! the identity was computed from those entries.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `BAZEL_RS_DEBUG_PYC`: comma-separated `off` (never compile), `log` (say
/// on stderr why a tree got no bytecode), `scripts` (also accept a `#!`
/// script as the interpreter: the tests' stand-in, which needs no real
/// Python). Like every `BAZEL_RS_DEBUG_*` variable it keeps the process from
/// saving an analysis snapshot.
const KNOB: &str = "BAZEL_RS_DEBUG_PYC";

/// The whole compile's wall-clock limit (compiling a full 3.13 stdlib takes
/// 0.4 s with 8 processes and 1.7 s with one here).
const TIME_LIMIT: Duration = Duration::from_secs(60);

/// At most this many interpreter processes per tree.
const MAX_PROCESSES: usize = 8;

/// Sources per process below which another process does not pay.
const SOURCES_PER_PROCESS: usize = 64;

/// What each interpreter process runs: NUL-separated source paths
/// (relative to the tree, its working directory) on stdin; each source
/// without a cache file is compiled where CPython's import would cache it
/// (`importlib.util.cache_from_source`), with its relative path as the
/// code's file name (the import system replaces it by the real one). A
/// source that does not compile (the stdlib's deliberately broken test
/// files) or cannot be written (a read-only directory) is skipped; any
/// other failure exits non-zero.
const SCRIPT: &str = "\
import sys, os, importlib.util, py_compile
for rel in sys.stdin.buffer.read().split(b'\\0'):
    if not rel:
        continue
    rel = os.fsdecode(rel)
    cfile = importlib.util.cache_from_source(rel)
    if os.path.lexists(cfile):
        continue
    try:
        py_compile.compile(rel, cfile=cfile, dfile=rel, doraise=True)
    except (py_compile.PyCompileError, OSError):
        pass
";

fn knob(word: &str) -> bool {
    std::env::var(KNOB).is_ok_and(|value| value.split(',').any(|part| part.trim() == word))
}

fn log(root: &Path, message: impl FnOnce() -> String) {
    if knob("log") {
        eprintln!("bazel-rs-pyc: {}: {}", root.display(), message());
    }
}

/// One entry of the tree as the repository left it (the store's snapshot).
pub struct Listed<'a> {
    pub name: &'a str,
    pub directory: bool,
    pub symlink: bool,
    pub mode: u32,
}

/// An interpreter tree [`detect`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// `bin/python3.N`, relative to the tree.
    interpreter: String,
    /// `lib/python3.N`.
    lib: String,
    /// `cpython-3N`: CPython's `sys.implementation.cache_tag`.
    tag: String,
    /// The sources under `lib` without a cache file (and whose `__pycache__`
    /// is no link), relative to the tree.
    sources: Vec<String>,
}

/// A derived entry [`compile`] wrote, relative to the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Derived {
    pub name: String,
    pub directory: bool,
    pub mode: u32,
    pub size: u64,
    pub sha256: String,
}

/// The cache file of `source` (`<dir>/<stem>.py`) for `tag`:
/// `<dir>/__pycache__/<stem>.<tag>.pyc` (PEP 3147,
/// importlib's cache_from_source without optimization). None for a name
/// that is not a plain `<stem>.py`.
fn cache_file(source: &str, tag: &str) -> Option<String> {
    let (dir, file) = source.rsplit_once('/')?;
    let stem = file.strip_suffix(".py").filter(|stem| !stem.is_empty())?;
    Some(format!("{dir}/__pycache__/{stem}.{tag}.pyc"))
}

/// The CPython installation in a tree with these entries, when the host can
/// run its interpreter (conservative: exactly one `lib/python3.N` with an
/// `os.py`, a regular executable `bin/python3.N` beside it whose header is
/// an executable of this host's OS and architecture). None otherwise, and
/// when [`KNOB`] says `off`.
pub fn detect<'a>(root: &Path, entries: impl IntoIterator<Item = Listed<'a>>) -> Option<Plan> {
    if knob("off") {
        return None;
    }
    let entries: BTreeMap<&str, Listed<'a>> = entries
        .into_iter()
        .map(|entry| (entry.name, entry))
        .collect();
    let regular = |name: &str| {
        entries
            .get(name)
            .is_some_and(|entry| !entry.directory && !entry.symlink)
    };
    let versions: Vec<&str> = entries
        .keys()
        .filter_map(|name| name.strip_prefix("lib/python3."))
        .filter_map(|rest| rest.strip_suffix("/os.py"))
        .filter(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let [minor] = versions.as_slice() else {
        return None;
    };
    let lib = format!("lib/python3.{minor}");
    let interpreter = format!("bin/python3.{minor}");
    if !regular(&format!("{lib}/os.py"))
        || !entries
            .get(lib.as_str())
            .is_some_and(|entry| entry.directory)
        || !regular(&interpreter)
        || entries[interpreter.as_str()].mode & 0o111 == 0
    {
        return None;
    }
    if !host_executable(&root.join(&interpreter)) {
        log(root, || {
            format!("{interpreter} is not an executable of this host")
        });
        return None;
    }
    let tag = format!("cpython-3{minor}");
    let prefix = format!("{lib}/");
    let sources: Vec<String> = entries
        .values()
        .filter(|entry| !entry.directory && !entry.symlink)
        .filter(|entry| entry.name.starts_with(&prefix) && entry.name.ends_with(".py"))
        .filter(|entry| !entry.name.split('/').any(|part| part == "__pycache__"))
        .filter(|entry| {
            cache_file(entry.name, &tag).is_some_and(|cache| {
                // Never through a link: rules_python 2.x links each
                // `__pycache__` to a directory outside the tree
                // (`/tmp/rules_python_pycache/...`, writable at run time),
                // and a compile must write nothing outside the tree.
                let pycache = cache.rsplit_once('/').map_or("", |(dir, _)| dir);
                !entries.contains_key(cache.as_str())
                    && entries
                        .get(pycache)
                        .is_none_or(|entry| entry.directory && !entry.symlink)
            })
        })
        .map(|entry| entry.name.to_owned())
        .collect();
    if sources.is_empty() {
        return None;
    }
    Some(Plan {
        interpreter,
        lib,
        tag,
        sources,
    })
}

/// Whether the file at `path` starts like an executable this host runs: an
/// ELF of this architecture (Linux), a thin Mach-O of this architecture
/// (macOS); with [`KNOB`] `scripts` (and in the library's own tests), also
/// a `#!` script.
fn host_executable(path: &Path) -> bool {
    let mut header = [0u8; 20];
    let read = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header));
    if read.is_err() {
        return (knob("scripts") || cfg!(test))
            && std::fs::read(path).is_ok_and(|bytes| bytes.starts_with(b"#!"));
    }
    if header.starts_with(b"#!") {
        return knob("scripts") || cfg!(test);
    }
    native_header(&header)
}

#[cfg(target_os = "linux")]
fn native_header(header: &[u8; 20]) -> bool {
    // e_ident: magic, ELFCLASS64, ELFDATA2LSB; e_machine at 18.
    let machine = match std::env::consts::ARCH {
        "x86_64" => 62u16,
        "aarch64" => 183,
        _ => return false,
    };
    header.starts_with(b"\x7fELF")
        && header[4] == 2
        && header[5] == 1
        && u16::from_le_bytes([header[18], header[19]]) == machine
}

#[cfg(target_os = "macos")]
fn native_header(header: &[u8; 20]) -> bool {
    // MH_MAGIC_64 (little-endian), then cputype.
    let cpu = match std::env::consts::ARCH {
        "x86_64" => 0x0100_0007u32,
        "aarch64" => 0x0100_000c,
        _ => return false,
    };
    header.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        && u32::from_le_bytes([header[4], header[5], header[6], header[7]]) == cpu
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn native_header(_header: &[u8; 20]) -> bool {
    false
}

/// What [`compile`] compares before and after: an entry's kind and stat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    /// `d` directory, `l` link, `f` regular file, `o` anything else (a
    /// FIFO, a socket, a device: never content of a tree, never bytecode).
    kind: u8,
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stat {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let kind = metadata.file_type();
        let kind = if kind.is_symlink() {
            b'l'
        } else if kind.is_dir() {
            b'd'
        } else if kind.is_file() {
            b'f'
        } else {
            b'o'
        };
        Stat {
            kind,
            dev: metadata.dev(),
            ino: metadata.ino(),
            mode: metadata.mode(),
            size: metadata.size(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    /// Unchanged as an entry the repository produced: a directory may gain
    /// entries (its times change), nothing else may change at all.
    fn unchanged(&self, now: &Stat) -> bool {
        if self.kind == b'd' {
            (self.kind, self.dev, self.ino, self.mode) == (now.kind, now.dev, now.ino, now.mode)
        } else {
            self == now
        }
    }
}

/// Every entry below `root` (not `root` itself) by relative name, never
/// following links, and what could not be walked: a name that is not
/// UTF-8, a directory or entry that cannot be read (not walked further).
fn walk(root: &Path) -> (BTreeMap<String, Stat>, Vec<String>) {
    fn visit(
        root: &Path,
        dir: &Path,
        out: &mut BTreeMap<String, Stat>,
        problems: &mut Vec<String>,
    ) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => return problems.push(format!("{}: {error}", dir.display())),
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(error) => {
                    problems.push(format!("{}: {error}", dir.display()));
                    continue;
                }
            };
            let Some(name) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
                problems.push(format!("non-UTF-8 name {}", path.display()));
                continue;
            };
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    problems.push(format!("{name}: {error}"));
                    continue;
                }
            };
            let stat = Stat::of(&metadata);
            out.insert(name.to_owned(), stat);
            if stat.kind == b'd' {
                visit(root, &path, out, problems);
            }
        }
    }
    let mut out = BTreeMap::new();
    let mut problems = Vec::new();
    visit(root, root, &mut out, &mut problems);
    (out, problems)
}

/// The first entry of `before` that changed or vanished, each looked at
/// again by itself (an entry the after-walk could not reach — below a new
/// unreadable directory, say — is not taken for a change).
fn first_changed(root: &Path, before: &BTreeMap<String, Stat>) -> Option<String> {
    before
        .iter()
        .find(|(name, stat)| {
            std::fs::symlink_metadata(root.join(name))
                .map_or(true, |now| !stat.unchanged(&Stat::of(&now)))
        })
        .map(|(name, _)| name.clone())
}

/// Remove every entry below `root` that `before` does not list (never
/// following links; names that are not UTF-8 included); entries of
/// `before` are left alone.
fn remove_new(root: &Path, before: &BTreeMap<String, Stat>) {
    fn visit(root: &Path, dir: &Path, before: &BTreeMap<String, Stat>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let known = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .and_then(|name| before.get(name));
            match known {
                Some(stat) if stat.kind == b'd' && metadata.is_dir() => visit(root, &path, before),
                Some(_) => {}
                None if metadata.is_dir() => {
                    make_writable(&path);
                    let _ = std::fs::remove_dir_all(&path);
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    visit(root, root, before);
}

/// Owner write and search permission on every directory below `path`
/// (included), never through links: an interpreter may leave a read-only
/// `__pycache__` that [`remove_new`] must still empty.
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700));
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}

/// Run the interpreter of `plan` over its sources in `root` (the unsealed
/// tree the repository left; nothing else writes it meanwhile) and return
/// the bytecode it wrote. `Ok(None)`: no bytecode (any failure; whatever was
/// written is removed again). `Err`: an entry that existed before changed
/// or disappeared, so the tree is no longer the one the store snapshotted.
pub fn compile(root: &Path, plan: &Plan) -> Result<Option<Vec<Derived>>, String> {
    let started = Instant::now();
    let (before, problems) = walk(root);
    if let Some(problem) = problems.first() {
        // (The store's own snapshot reads every entry: not expected.)
        log(root, || format!("no bytecode: {problem}"));
        return Ok(None);
    }
    let outcome = run(root, plan);
    // Whatever happened, no entry the repository produced may have changed.
    if let Some(name) = first_changed(root, &before) {
        remove_new(root, &before);
        return Err(format!(
            "{}: {name} changed while its Python bytecode was compiled",
            root.display()
        ));
    }
    let derived = outcome.and_then(|()| {
        let (after, problems) = walk(root);
        match problems.first() {
            Some(problem) => Err(format!("unexpected entry: {problem}")),
            None => collect(root, plan, &before, &after),
        }
    });
    match derived {
        Ok(derived) => {
            log(root, || {
                format!(
                    "compiled {} files of {} in {:.2} s",
                    derived.iter().filter(|entry| !entry.directory).count(),
                    plan.lib,
                    started.elapsed().as_secs_f64()
                )
            });
            Ok(Some(derived))
        }
        Err(error) => {
            log(root, || format!("no bytecode: {error}"));
            remove_new(root, &before);
            Ok(None)
        }
    }
}

/// The entries `after` has and `before` has not, each the bytecode of a
/// source of `plan` or a `__pycache__` directory below its `lib` holding
/// it; anything else fails.
fn collect(
    root: &Path,
    plan: &Plan,
    before: &BTreeMap<String, Stat>,
    after: &BTreeMap<String, Stat>,
) -> Result<Vec<Derived>, String> {
    let expected: BTreeSet<String> = plan
        .sources
        .iter()
        .filter_map(|source| cache_file(source, &plan.tag))
        .collect();
    let mut derived = Vec::new();
    for (name, stat) in after {
        if before.contains_key(name) {
            continue;
        }
        let unexpected = || format!("unexpected entry {name}");
        // No special bits on anything the store publishes.
        if stat.mode & 0o7000 != 0 {
            return Err(unexpected());
        }
        let mode = stat.mode & 0o777;
        match stat.kind {
            b'd' if name.starts_with(&format!("{}/", plan.lib))
                && name.rsplit('/').next() == Some("__pycache__") =>
            {
                derived.push(Derived {
                    name: name.clone(),
                    directory: true,
                    mode,
                    size: 0,
                    sha256: String::new(),
                });
            }
            b'f' if expected.contains(name) => {
                use sha2::Digest;
                let path = root.join(name);
                let bytes = read_regular(&path).map_err(|e| format!("{name}: {e}"))?;
                let now = std::fs::symlink_metadata(&path).map_err(|e| format!("{name}: {e}"))?;
                if Stat::of(&now) != *stat {
                    return Err(format!("{name} changed while it was read"));
                }
                derived.push(Derived {
                    name: name.clone(),
                    directory: false,
                    mode,
                    size: bytes.len() as u64,
                    sha256: format!("{:x}", sha2::Sha256::digest(&bytes)),
                });
            }
            _ => return Err(unexpected()),
        }
    }
    Ok(derived)
}

/// The bytes of the regular file at `path`: opened without following a
/// link and without blocking (a FIFO put there meanwhile fails instead of
/// waiting for a writer).
fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Start the interpreter processes over shares of the sources and wait for
/// them (all succeed within [`TIME_LIMIT`], else an error; the processes
/// still running then are killed).
fn run(root: &Path, plan: &Plan) -> Result<(), String> {
    let processes = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_PROCESSES)
        .min(plan.sources.len().div_ceil(SOURCES_PER_PROCESS))
        .max(1);
    let mut shares = vec![Vec::new(); processes];
    for (index, source) in plan.sources.iter().enumerate() {
        let share = &mut shares[index % processes];
        share.extend_from_slice(source.as_bytes());
        share.push(0);
    }
    let interpreter = root.join(&plan.interpreter);
    let mut children = Vec::new();
    let mut failure = None;
    for share in shares {
        match start(root, &interpreter) {
            Ok(mut child) => {
                let stdin = child.stdin.take();
                let stderr = child.stderr.take();
                // Written and read beside the wait: a share bigger than a
                // pipe, or an interpreter that never reads, cannot block
                // the deadline.
                let writer = std::thread::spawn(move || {
                    if let Some(mut stdin) = stdin {
                        let _ = stdin.write_all(&share);
                    }
                });
                let reader = std::thread::spawn(move || {
                    let mut tail = Vec::new();
                    if let Some(stderr) = stderr {
                        let mut buffer = [0u8; 4096];
                        let mut stderr = stderr;
                        while let Ok(read) = stderr.read(&mut buffer) {
                            if read == 0 {
                                break;
                            }
                            tail.extend_from_slice(&buffer[..read]);
                            if tail.len() > 4096 {
                                tail.drain(..tail.len() - 4096);
                            }
                        }
                    }
                    tail
                });
                children.push((child, writer, reader));
            }
            Err(error) => {
                failure = Some(format!("cannot start {}: {error}", interpreter.display()));
                break;
            }
        }
    }
    let deadline = Instant::now() + TIME_LIMIT;
    // Whether each process exited (successfully), looked at without reaping
    // it: until its group is killed below, the leader keeps the group's ID
    // from being reused.
    let mut exited: Vec<Option<bool>> = vec![None; children.len()];
    while failure.is_none() && exited.iter().any(Option::is_none) {
        for (index, (child, _, _)) in children.iter().enumerate() {
            if exited[index].is_none() {
                use rustix::process::{WaitId, WaitIdOptions, waitid};
                match waitid(
                    WaitId::Pid(rustix::process::Pid::from_child(child)),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
                ) {
                    Ok(Some(status)) => exited[index] = Some(status.exit_status() == Some(0)),
                    Ok(None) => {}
                    Err(error) => failure = Some(error.to_string()),
                }
            }
        }
        if exited.contains(&Some(false)) {
            break;
        }
        if Instant::now() >= deadline {
            failure = Some(format!("timed out after {} s", TIME_LIMIT.as_secs()));
            break;
        }
        if exited.iter().any(Option::is_none) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // Every process of every group, finished or not: nothing an interpreter
    // started may write into the tree after the check, or hold its pipes.
    // Each group is led by its interpreter (`process_group(0)`), which is
    // not reaped yet, so the ID is still that group's.
    for (child, _, _) in &children {
        let _ = rustix::process::kill_process_group(
            rustix::process::Pid::from_child(child),
            rustix::process::Signal::KILL,
        );
    }
    let mut threads = Vec::new();
    for (mut child, writer, reader) in children {
        let _ = child.wait();
        // Reaped: the ID may be reused (crate::spawn_lock registered the
        // group with the memory watchdog).
        crate::memory_limit::unregister_live_group(child.id());
        threads.push((writer, reader));
    }
    // A process that left its group may still hold a pipe: its threads are
    // left behind (detached) after a short grace instead of being waited for.
    let grace = Instant::now() + Duration::from_secs(1);
    while Instant::now() < grace
        && threads
            .iter()
            .any(|(writer, reader)| !writer.is_finished() || !reader.is_finished())
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut stderr_tail = Vec::new();
    for (writer, reader) in threads {
        if writer.is_finished() {
            let _ = writer.join();
        }
        if reader.is_finished()
            && let Ok(tail) = reader.join()
            && stderr_tail.is_empty()
        {
            stderr_tail = tail;
        }
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    if exited.contains(&Some(false)) {
        return Err(format!(
            "{} exited with a failure: {}",
            plan.interpreter,
            String::from_utf8_lossy(&stderr_tail).trim()
        ));
    }
    Ok(())
}

/// One interpreter process in `root`: a clean environment (no variable at
/// all: no `PYTHON*`, no `SOURCE_DATE_EPOCH`, no proxy), isolated mode
/// (`-I`: no environment variables, no user site, neither the working
/// directory nor the script's in `sys.path`, so nothing of the tree shadows
/// the standard library), no `site` import, its own process group, and —
/// where the kernel
/// lets an unprivileged process have them — its own user and network
/// namespaces (no network at all; the user is unmapped, which the files
/// written never see: they get the caller's owner).
fn start(root: &Path, interpreter: &PathBuf) -> std::io::Result<std::process::Child> {
    let mut command = Command::new(interpreter);
    command
        .args(["-I", "-S", "-B", "-X", "utf8", "-c", SCRIPT])
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    isolate(&mut command);
    crate::spawn_lock::spawn_with(&mut command, crate::signals::Defaults::ProcessWrapper)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn isolate(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: runs in the forked child before exec: one raw system call, no
    // allocation, no lock. The child is single-threaded, as CLONE_NEWUSER
    // requires; a kernel that refuses (no unprivileged user namespaces)
    // leaves the child as it is.
    unsafe {
        command.pre_exec(|| {
            let _ = libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET);
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn isolate(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(entries: &[(&'static str, bool, u32)]) -> Vec<Listed<'static>> {
        entries
            .iter()
            .map(|&(name, directory, mode)| Listed {
                name,
                directory,
                symlink: false,
                mode,
            })
            .collect()
    }

    #[test]
    fn cache_files_follow_pep_3147() {
        assert_eq!(
            cache_file("lib/python3.13/os.py", "cpython-313").as_deref(),
            Some("lib/python3.13/__pycache__/os.cpython-313.pyc")
        );
        assert_eq!(
            cache_file("lib/python3.13/a.b.py", "cpython-313").as_deref(),
            Some("lib/python3.13/__pycache__/a.b.cpython-313.pyc")
        );
        assert_eq!(cache_file("lib/python3.13/.py", "cpython-313"), None);
        assert_eq!(cache_file("os.py", "cpython-313"), None);
    }

    #[test]
    fn detection_is_conservative() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("bin")).unwrap();
        // Not an executable of this host: no plan.
        std::fs::write(root.path().join("bin/python3.13"), b"\x7fELF\x01\x01").unwrap();
        let tree = [
            ("lib", true, 0o755),
            ("lib/python3.13", true, 0o755),
            ("lib/python3.13/os.py", false, 0o644),
            ("lib/python3.13/json", true, 0o755),
            ("lib/python3.13/json/__init__.py", false, 0o644),
            ("bin", true, 0o755),
            ("bin/python3.13", false, 0o755),
        ];
        assert_eq!(detect(root.path(), listed(&tree)), None);
        // A native executable header: a plan over both sources.
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        let machine: u16 = match std::env::consts::ARCH {
            "x86_64" => 62,
            _ => 183,
        };
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        std::fs::write(root.path().join("bin/python3.13"), header).unwrap();
        if cfg!(target_os = "linux") {
            let plan = detect(root.path(), listed(&tree)).unwrap();
            assert_eq!(plan.tag, "cpython-313");
            assert_eq!(
                plan.sources,
                ["lib/python3.13/json/__init__.py", "lib/python3.13/os.py"]
            );
        }
        // Not executable, two versions, no os.py: no plan.
        let mut not_executable = tree;
        not_executable[6].2 = 0o644;
        assert_eq!(detect(root.path(), listed(&not_executable)), None);
        let mut two = tree.to_vec();
        two.extend([
            ("lib/python3.12", true, 0o755),
            ("lib/python3.12/os.py", false, 0o644),
        ]);
        assert_eq!(detect(root.path(), listed(&two)), None);
        assert_eq!(detect(root.path(), listed(&tree[..2])), None);
        // A linked `__pycache__` (rules_python 2.x): never written through.
        let mut linked: Vec<Listed<'static>> = listed(&tree);
        linked.push(Listed {
            name: "lib/python3.13/json/__pycache__",
            directory: false,
            symlink: true,
            mode: 0,
        });
        if cfg!(target_os = "linux") {
            assert_eq!(
                detect(root.path(), linked).unwrap().sources,
                ["lib/python3.13/os.py"]
            );
        }
        // A shipped cache file is content: its source is not compiled.
        let mut shipped = tree.to_vec();
        shipped.extend([
            ("lib/python3.13/__pycache__", true, 0o755),
            (
                "lib/python3.13/__pycache__/os.cpython-313.pyc",
                false,
                0o644,
            ),
        ]);
        if cfg!(target_os = "linux") {
            assert_eq!(
                detect(root.path(), listed(&shipped)).unwrap().sources,
                ["lib/python3.13/json/__init__.py"]
            );
        }
    }
}
