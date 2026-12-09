//! Deterministic, source-only Bazel glob subset (no external dependencies).
//!
//! Bare `*` matches even leading dots; compound patterns must start with `.`
//! to include hidden names (Bazel's documented hidden-file rule). Exclusions
//! filter already discovered paths and do not apply that hidden-name rule.
//! `**` is permitted
//! only as a whole component and matches zero or more components. Other glob
//! dialects (`?`, brackets, braces, backslash escapes) are explicitly rejected.
//! Paths must be relative, UTF-8, and contain no empty, dot, or parent components.
//! Subpackages and nested workspaces are excluded, including their directory
//! names. The implementation reserves `.git`, `.direnv`, and `bazel-rs-out`
//! directories at every depth; generated outputs live in the latter, not in
//! the source tree. Ordinary source directories named `target` or `bazel-out`
//! are not assumed to be generated outputs.
//! Include traversal is filesystem-type-aware: `plain/**` cannot match a
//! regular file named `plain`, although it can match a directory named `plain`.
//! Exclusions are path filters, so their zero-component `**` match does not
//! require a directory.
//!
//! Symlinks are followed as in Bazel (see [`glob`]): links to files and
//! directories count as such under the link's own path, dangling links are
//! skipped, and symlink cycles and infinite expansions are Bazel's errors even
//! for entries an exclusion removes (Bazel's Skyframe glob evaluates only the
//! include patterns). Where links may point is the shared
//! `source_links::LinkPolicy` (docs/ARCHIVE_SYMLINKS.md). Reserved trees are
//! ignored. Special filesystem objects are unsupported.
//!
//! Directories matched by the repository's ignored subdirectories
//! (`.bazelignore` prefixes and REPO.bazel `ignore_directories()` patterns,
//! `crate::ignored`) are neither results nor traversed, exactly like Bazel's
//! `DirectoryDirentProducer`/`GlobFunction` `matchingEntry` checks on the
//! repository-relative directory path. Regular files are never checked.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct Pattern<'a> {
    text: &'a str,
    components: Vec<&'a str>,
    /// subpackages uses UnixGlob's full literal/matching dialect. Keep the
    /// older glob subset independent; notably parentheses and exclusions differ.
    subpackages: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    IncludeDirectory,
    IncludeFile,
    Exclude,
}

impl<'a> Pattern<'a> {
    fn parse(text: &'a str) -> Result<Self, String> {
        let components: Vec<_> = text.split('/').collect();
        for component in &components {
            if component.is_empty() || matches!(*component, "." | "..") {
                return Err(format!(
                    "invalid glob pattern {text:?}: paths must be relative with no empty, '.' or '..' components"
                ));
            }
            if component.contains("**") && *component != "**" {
                return Err(format!(
                    "invalid glob pattern {text:?}: '**' must be an entire path component"
                ));
            }
            if component
                .chars()
                .any(|c| c.is_control() || matches!(c, '?' | '[' | ']' | '{' | '}' | '\\' | ':'))
            {
                return Err(format!(
                    "unsupported glob pattern {text:?}: only '*' and whole-component '**' wildcards are supported; escapes, control characters and ':' are not supported"
                ));
            }
        }
        Ok(Self {
            text,
            components,
            subpackages: false,
        })
    }

    fn subpackages(text: &'a str) -> Result<Self, String> {
        let error = if text.contains('?') {
            Some("wildcard ? forbidden".to_owned())
        } else {
            subpackages_pattern_error(text)
        };
        if let Some(error) = error {
            return Err(format!("invalid glob pattern '{text}': {error}"));
        }
        Ok(Self {
            text,
            components: text.split('/').collect(),
            subpackages: true,
        })
    }

    fn component_matches(&self, pattern: &str, name: &str) -> bool {
        if self.subpackages {
            // UnixGlob uses a literal lookup (not its regex matcher) when
            // there is no wildcard. Parentheses in literal names survive.
            if pattern.contains('*') {
                crate::ignored::segment_matches(pattern, name)
            } else {
                pattern == name
            }
        } else {
            component_matches(pattern, name)
        }
    }

    /// Stack-allocated NFA state bitmask for patterns with fewer than 63
    /// components (virtually all real glob patterns), avoiding per-segment
    /// `Vec<bool>` heap allocations.
    #[inline]
    fn close_bits(&self, mut bits: u64) -> u64 {
        for (index, component) in self.components.iter().enumerate() {
            if (bits & (1u64 << index)) != 0 && *component == "**" {
                bits |= 1u64 << (index + 1);
            }
        }
        bits
    }

    #[inline]
    fn step_bits(&self, states: u64, component: &str, mode: MatchMode, close_after: bool) -> u64 {
        let mut next = 0u64;
        let mut active = states & ((1u64 << self.components.len()) - 1);
        while active != 0 {
            let index = active.trailing_zeros() as usize;
            active &= active - 1;
            let pattern = self.components[index];
            if pattern == "**" {
                next |= (1u64 << index) | (1u64 << (index + 1));
            } else if match mode {
                MatchMode::Exclude => wildcard_matches(pattern, component),
                _ => self.component_matches(pattern, component),
            } {
                next |= 1u64 << (index + 1);
            }
        }
        if close_after {
            self.close_bits(next)
        } else {
            next
        }
    }

    fn match_bits(&self, path: &str, mode: MatchMode) -> u64 {
        let mut states = self.close_bits(1u64);
        if path.is_empty() {
            return states;
        }
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            let close_after = mode != MatchMode::IncludeFile || components.peek().is_some();
            states = self.step_bits(states, component, mode, close_after);
            if states == 0 {
                return 0;
            }
        }
        states
    }

    fn step_vec(
        &self,
        states: &[bool],
        component: &str,
        mode: MatchMode,
        close_after: bool,
    ) -> Vec<bool> {
        let mut next = vec![false; states.len()];
        for (index, pattern) in self.components.iter().enumerate() {
            if states[index] {
                if *pattern == "**" {
                    next[index] = true;
                    next[index + 1] = true;
                } else if match mode {
                    MatchMode::Exclude => wildcard_matches(pattern, component),
                    _ => self.component_matches(pattern, component),
                } {
                    next[index + 1] = true;
                }
            }
        }
        if close_after {
            self.close(&mut next);
        }
        next
    }

    // NFA states are positions between pattern components. Epsilon closure
    // lets ** consume zero components; its self-loop consumes one component.
    // This is iterative even for adversarially deep paths and patterns.
    fn states(&self, path: &str) -> Vec<bool> {
        self.match_states(path, MatchMode::IncludeDirectory)
    }

    fn match_states(&self, path: &str, mode: MatchMode) -> Vec<bool> {
        if self.components.len() < 63 {
            let bits = self.match_bits(path, mode);
            return (0..=self.components.len())
                .map(|i| (bits & (1u64 << i)) != 0)
                .collect();
        }
        let mut states = vec![false; self.components.len() + 1];
        states[0] = true;
        self.close(&mut states);
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            let close_after = mode != MatchMode::IncludeFile || components.peek().is_some();
            states = self.step_vec(&states, component, mode, close_after);
        }
        states
    }

    fn close(&self, states: &mut [bool]) {
        for (index, component) in self.components.iter().enumerate() {
            if states[index] && *component == "**" {
                states[index + 1] = true;
            }
        }
    }

    /// Whether some include traversal consumed the last component of `path`
    /// with a wildcard component (Bazel's PatternWithWildcardProducer, which
    /// alone checks directory links for unbounded ancestor expansion; a
    /// literal component is a plain FileValue lookup,
    /// PatternWithoutWildcardProducer.java:70-97).
    fn reached_by_wildcard(&self, path: &str) -> bool {
        let (parent, last) = match path.rsplit_once('/') {
            Some((parent, last)) => (Some(parent), last),
            None => (None, path),
        };
        if self.components.len() < 63 {
            let states = match parent {
                Some(parent) => self.match_bits(parent, MatchMode::IncludeDirectory),
                None => self.close_bits(1u64),
            };
            return self.components.iter().enumerate().any(|(index, pattern)| {
                (states & (1u64 << index)) != 0
                    && pattern.contains('*')
                    && (*pattern == "**" || self.component_matches(pattern, last))
            });
        }
        let states = match parent {
            Some(parent) => self.states(parent),
            None => {
                let mut states = vec![false; self.components.len() + 1];
                states[0] = true;
                self.close(&mut states);
                states
            }
        };
        self.components.iter().enumerate().any(|(index, pattern)| {
            states[index]
                && pattern.contains('*')
                && (*pattern == "**" || self.component_matches(pattern, last))
        })
    }

    /// Whether some state still to consume a component (of `states`, from
    /// [`Self::states`]) is a wildcard component: UnixGlob reads a directory
    /// before the next component only then (vfs/UnixGlob.java:778-788).
    fn wildcard_next(&self, states: &[bool]) -> bool {
        self.components
            .iter()
            .zip(states)
            .any(|(component, active)| *active && component.contains('*'))
    }

    fn matches(&self, path: &str) -> bool {
        if self.components.len() < 63 {
            (self.match_bits(path, MatchMode::Exclude) & (1u64 << self.components.len())) != 0
        } else {
            self.match_states(path, MatchMode::Exclude)[self.components.len()]
        }
    }

    fn matches_file(&self, path: &str) -> bool {
        if self.components.len() < 63 {
            (self.match_bits(path, MatchMode::IncludeFile) & (1u64 << self.components.len())) != 0
        } else {
            self.match_states(path, MatchMode::IncludeFile)[self.components.len()]
        }
    }
}

fn component_matches(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && pattern != "*" && !pattern.starts_with('.') {
        return false;
    }
    wildcard_matches(pattern, name)
}

fn wildcard_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.as_bytes();
    let name = name.as_bytes();
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    let mut retry = 0;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = n;
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some(position) = star {
            retry += 1;
            n = retry;
            p = position + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// What a `glob()` call produced: its results, or the package-level errors
/// Bazel reports for it after the BUILD file was evaluated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobOutcome {
    /// Sorted, unique package-relative paths (empty after an I/O error).
    pub paths: Vec<String>,
    /// The legacy globber's IOException, already in StarlarkNativeModule's
    /// `error globbing [INCLUDES] - [EXCLUDES] op=OP: MESSAGE` form
    /// (packages/StarlarkNativeModule.java:851-876).
    pub io_error: Option<String>,
    /// The Skyframe glob's FileSymlinkInfiniteExpansionException
    /// (PatternWithWildcardProducer.java:181-197).
    pub symlink_issue: Option<crate::source_links::SymlinkIssue>,
}

/// Bazel's report of a Skyframe glob symlink issue: the package error
/// `Symlink issue while evaluating globs: …` (PackageFunction.java:576-584)
/// for the package display `package`. Genuine Bazel 9.3 prints no
/// `infinite symlink expansion detected` uniqueness event for it (paired
/// capture, tests/fixtures/glob_symlinks/reference_receipt.json A2).
pub fn symlink_issue_error(issue: &crate::source_links::SymlinkIssue, package: &str) -> String {
    format!(
        "no such package '{package}': Symlink issue while evaluating globs: {}",
        issue.user_friendly()
    )
}

/// Native safety cap on directory entries visited below symlinked host
/// directories in one glob pattern (Bazel has none).
const MAX_HOST_ENTRIES: usize = 100_000;

/// A directory still to be listed by one pattern's traversal.
struct Pending {
    /// The logical path (below the canonical repository root, through links);
    /// listed and statted through the kernel like Bazel's UnixGlob.
    logical: PathBuf,
    /// Its symlink-free path.
    real: PathBuf,
    /// The root that owns it (the repository, a materialized root reached by
    /// a link, or a followed host directory).
    anchor: PathBuf,
    /// Reached through a link to a host path outside every repository.
    host: bool,
    relative: String,
    /// Its entries when already read by UnixGlob's early readdir (see
    /// [`Walker::walk`]).
    listing: Option<Vec<crate::observed_fs::DirEntry>>,
}

/// One include pattern's traversal result.
enum Walk {
    Done(BTreeSet<String>),
    /// An I/O error of UnixGlob's `statIfFound`/`readdir`.
    Io(String),
}

/// UnixGlob's `[unix_jni.cc:382] PATH (strerror)` stat failure text
/// (unix_jni.cc PostException via `NativePosixFiles.stat`).
fn jni_error(path: &Path, error: &io::Error) -> String {
    jni_error_at(382, path, error)
}

/// A JNI IOException `[unix_jni.cc:LINE] PATH (strerror)` raised by
/// POST_EXCEPTION_FROM_ERRNO at `line` of unix_jni.cc.
fn jni_error_at(line: u32, path: &Path, error: &io::Error) -> String {
    let text = error.to_string();
    let text = text
        .rsplit_once(" (os error ")
        .map_or(text.as_str(), |(message, _)| message);
    format!("[unix_jni.cc:{line}] {} ({text})", path.display())
}

/// UnixGlob's `readdir` (`NativePosixFiles.readdir`, unix_jni.cc:552-601):
/// an `opendir` failure is `[unix_jni.cc:562] PATH (strerror)`, a `readdir`
/// failure `[unix_jni.cc:581] PATH (strerror)`; both are the legacy globber's
/// IOException (DefaultSyscallCache.readdirImpl does not wrap them).
///
/// The listing is recorded for the analysis snapshot projected to what the
/// walker uses (crate::observed_fs, [`listing_keeps`]); a host directory
/// reached through a link keeps every entry (the native safety cap counts
/// them all).
fn read_listing(
    directory: &Path,
    pattern: &Pattern<'_>,
    relative: &str,
    host: bool,
    excludes: &[String],
) -> Result<Vec<crate::observed_fs::DirEntry>, String> {
    let full = host || pattern.subpackages;
    let projection = if !excludes.is_empty() && !pattern.subpackages {
        // The regular files the excludes remove are never results: the
        // recorded listing's digest leaves them out (the walker sees them).
        crate::observed_fs::Projection::Excluding {
            pattern: (!full).then(|| pattern.text.to_owned()),
            relative: relative.to_owned(),
            excludes: excludes.to_vec(),
        }
    } else if full {
        // The existing Glob projection implements glob's restricted dialect.
        // A full listing conservatively records BUILD additions/removals and
        // all names in subpackages' wider dialect without changing that schema.
        crate::observed_fs::Projection::All
    } else {
        crate::observed_fs::Projection::Glob {
            pattern: pattern.text.to_owned(),
            relative: relative.to_owned(),
        }
    };
    crate::observed_fs::read_dir_projected(directory, &projection)
        .map_err(|error| jni_error_at(562, directory, &error))?
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| jni_error_at(581, directory, &error))
}

/// Pre-parsed pattern + precomputed parent directory NFA state for stepping
/// single directory entry names without reparsing or allocating `{relative}/{name}`.
pub(crate) struct CompiledPattern<'a> {
    pattern: Pattern<'a>,
    base_bits: Option<u64>,
    base_vec: Vec<bool>,
}

impl<'a> CompiledPattern<'a> {
    pub(crate) fn compile(text: &'a str, relative: &str, mode: bool) -> Option<Self> {
        let pattern = Pattern::parse(text).ok()?;
        let match_mode = if mode {
            MatchMode::Exclude
        } else {
            MatchMode::IncludeDirectory
        };
        if pattern.components.len() < 63 {
            let base = if relative.is_empty() {
                pattern.close_bits(1u64)
            } else {
                pattern.match_bits(relative, match_mode)
            };
            Some(Self {
                pattern,
                base_bits: Some(base),
                base_vec: Vec::new(),
            })
        } else {
            let base = if relative.is_empty() {
                let mut states = vec![false; pattern.components.len() + 1];
                states[0] = true;
                pattern.close(&mut states);
                states
            } else {
                pattern.match_states(relative, match_mode)
            };
            Some(Self {
                pattern,
                base_bits: None,
                base_vec: base,
            })
        }
    }

    /// Whether stepping `name` leaves any active include state (matches [`listing_keeps`]).
    #[inline]
    pub(crate) fn keeps_name(&self, name: &str) -> bool {
        if let Some(base) = self.base_bits {
            self.pattern
                .step_bits(base, name, MatchMode::IncludeDirectory, true)
                != 0
        } else {
            self.pattern
                .step_vec(&self.base_vec, name, MatchMode::IncludeDirectory, true)
                .contains(&true)
        }
    }

    /// Whether stepping `name` reaches the accept state as an exclusion (matches [`excluded_entry`]).
    #[inline]
    pub(crate) fn excludes_name(&self, name: &str) -> bool {
        if let Some(base) = self.base_bits {
            (self.pattern.step_bits(base, name, MatchMode::Exclude, true)
                & (1u64 << self.pattern.components.len()))
                != 0
        } else {
            self.pattern
                .step_vec(&self.base_vec, name, MatchMode::Exclude, true)
                [self.pattern.components.len()]
        }
    }
}

/// Precompiled directory listing projection for `observed_fs::read_dir_projected`
/// and `snapshot::validate` — parses patterns and steps `relative` once per
/// directory instead of once per entry.
pub(crate) struct CompiledListing<'a> {
    include: Option<Option<CompiledPattern<'a>>>,
    excludes: Vec<CompiledPattern<'a>>,
}

impl<'a> CompiledListing<'a> {
    pub(crate) fn new(pattern: Option<&'a str>, relative: &str, excludes: &'a [String]) -> Self {
        let include = pattern.map(|p| CompiledPattern::compile(p, relative, false));
        let excludes = excludes
            .iter()
            .filter_map(|p| CompiledPattern::compile(p, relative, true))
            .collect();
        Self { include, excludes }
    }

    #[inline]
    pub(crate) fn keeps(&self, name: &std::ffi::OsStr) -> bool {
        let Some(include) = &self.include else {
            return true;
        };
        let Some(name) = name.to_str() else {
            return true;
        };
        if matches!(name, "BUILD" | "BUILD.bazel") {
            return true;
        }
        match include {
            Some(compiled) => compiled.keeps_name(name),
            None => true,
        }
    }

    #[inline]
    pub(crate) fn excluded_file(&self, name: &std::ffi::OsStr) -> bool {
        if self.excludes.is_empty() {
            return false;
        }
        let Some(name) = name.to_str() else {
            return false;
        };
        if matches!(name, "BUILD" | "BUILD.bazel") {
            return false;
        }
        self.excludes
            .iter()
            .any(|compiled| compiled.excludes_name(name))
    }
}

/// Whether a `glob()`'s exclude patterns remove the entry `name` of the
/// directory at `relative` (below the package), as a file
/// (crate::observed_fs::Projection::Excluding).
pub(crate) fn excluded_entry(excludes: &[String], relative: &str, name: &std::ffi::OsStr) -> bool {
    CompiledListing::new(None, relative, excludes).excluded_file(name)
}

/// An exclusion whose split segments include an empty, `.` or `..` one: no
/// path below a package has such a segment, so UnixGlob's exclusion match
/// never succeeds.
fn never_matching_exclusion(text: &str) -> bool {
    text.split('/')
        .any(|segment| matches!(segment, "" | "." | ".."))
}

/// Whether the glob walker uses the entry `name` of the directory at
/// `relative` (below the package) for the include `pattern` — the snapshot
/// projection of its listings (crate::observed_fs::Projection::Glob): an
/// entry the pattern matches or descends into (`Walker::walk`'s state
/// check), a BUILD marker (`is_subpackage` answers from a subdirectory's
/// early listing) and a name that is not UTF-8 (the walker's error).
pub(crate) fn listing_keeps(pattern: &str, relative: &str, name: &std::ffi::OsStr) -> bool {
    CompiledListing::new(Some(pattern), relative, &[]).keeps(name)
}

/// Return the results of `glob()` like Bazel 9.3's SINGLE_GLOBS_HYBRID
/// globbing (PackageFunction.java:1533, PackageFunctionWithSingleGlobsDep):
///
/// * Results and I/O errors come from the legacy globber (GlobCache over
///   UnixGlob, `vfs/UnixGlob.java:771-882`), one include pattern at a time in
///   order (`GlobCache.globUnsorted`, packages/GlobCache.java:261-291): symlink
///   dirents are statted following links (`statIfFound`, SyscallCache.java:61-63)
///   on their logical path, so a dangling link is skipped and a symlink cycle,
///   a link to its own descendant or a recursion through a link to an ancestor
///   fails in the kernel (`Too many levels of symbolic links`, after 40 links
///   in one path) exactly where Bazel's does; that I/O error is reported in
///   [`GlobOutcome::io_error`] and wins over everything else at package level
///   (PackageFunction.java:551-591: thrown before the Skyframe globs exist).
/// * Directories with a BUILD/BUILD.bazel file (followed) are subpackages
///   (`GlobCache.isSubPackage`, :131-156); ignored subdirectories are neither
///   results nor traversed. No other marker is a boundary: Bazel 9.3 has no
///   nested repositories (`LocalRepositoryLookupFunction.java:27-35`).
/// * Without an I/O error, the Skyframe glob's only observable error is an
///   unbounded ancestor expansion of a directory link reached by a wildcard
///   component (PatternWithWildcardProducer.java:181-197, a link to the
///   package directory or an ancestor package that the legacy globber does not
///   traverse because it has a BUILD file), in [`GlobOutcome::symlink_issue`].
/// * `allow_empty=False` failures use GlobberUtils' texts
///   (packages/GlobberUtils.java:24-55).
///
/// Where links may point is `links` (`source_links::LinkPolicy`).
#[allow(clippy::too_many_arguments)]
pub fn glob(
    root: &Path,
    package: &str,
    includes: &[String],
    excludes: &[String],
    exclude_directories: bool,
    allow_empty: bool,
    ignored: &crate::ignored::IgnoredSubdirectories,
    links: &crate::source_links::LinkPolicy,
) -> Result<GlobOutcome, String> {
    let patterns = includes
        .iter()
        .map(|text| Pattern::parse(text))
        .collect::<Result<Vec<_>, _>>()?;
    // Exclusions are never validated by UnixGlob.checkPatternForError
    // (UnixGlob.removeExcludes, :889-905, matches split segments): a pattern
    // with an empty, `.` or `..` segment (or an absolute one) matches no path
    // and is dropped (aspect's bazel-examples `exclude = ["dist/"]`, B76).
    let exclusions = excludes
        .iter()
        .filter(|text| !never_matching_exclusion(text))
        .map(|text| Pattern::parse(text))
        .collect::<Result<Vec<_>, _>>()?;
    // Also validates package paths and regular BUILD files.
    crate::workspace::package_build_file(root, package)?;
    let canonical_root = crate::observed_fs::canonicalize(root)
        .map_err(|error| format!("cannot resolve repository root {}: {error}", root.display()))?;
    let directory = if package.is_empty() {
        canonical_root.clone()
    } else {
        canonical_root.join(package)
    };
    let walker = Walker {
        canonical_root: &canonical_root,
        directory: &directory,
        package,
        exclude_directories,
        subpackages: false,
        excludes,
        ignored,
        links,
    };
    let mut values = crate::source_links::FileValues::default();
    let mut symlink_issue = None;
    let mut deferred = None;
    let mut results = BTreeSet::new();
    for (pattern, text) in patterns.iter().zip(includes) {
        match walker.walk(pattern, &mut values, &mut symlink_issue, &mut deferred)? {
            Walk::Io(error) => {
                let excluded = if excludes.is_empty() {
                    String::new()
                } else {
                    format!(" - [{}]", excludes.join(", "))
                };
                let operation = if exclude_directories {
                    "FILES"
                } else {
                    "FILES_AND_DIRS"
                };
                return Ok(GlobOutcome {
                    paths: Vec::new(),
                    io_error: Some(format!(
                        "error globbing [{}]{excluded} op={operation}: {error}",
                        includes.join(", ")
                    )),
                    symlink_issue: None,
                });
            }
            Walk::Done(paths) => {
                if !allow_empty && paths.is_empty() {
                    return Err(format!(
                        "glob pattern '{text}' didn't match anything, but allow_empty is set to False (the default value of allow_empty can be set with --incompatible_disallow_empty_glob)."
                    ));
                }
                results.extend(paths);
            }
        }
    }
    // A boundary lookup the legacy globber treated as missing (is_subpackage):
    // only now, as no legacy I/O error preempted the Skyframe glob.
    if let Some(error) = deferred {
        return Err(error);
    }
    results.retain(|path| !exclusions.iter().any(|pattern| pattern.matches(path)));
    if !allow_empty && results.is_empty() {
        return Err("all files in the glob have been excluded, but allow_empty is set to False (the default value of allow_empty can be set with --incompatible_disallow_empty_glob).".to_owned());
    }
    Ok(GlobOutcome {
        paths: results.into_iter().collect(),
        io_error: None,
        symlink_issue,
    })
}

/// Per-package, per-include cache (GlobCache.getGlobUnsortedAsync). Exclusions
/// and allow_empty do not trigger another filesystem walk. The link policy is
/// part of the key because repository materialization can change it mid-load.
#[derive(Default)]
pub(crate) struct SubpackagesCache {
    patterns: HashMap<(String, crate::source_links::LinkPolicy), SubpackagePattern>,
    #[cfg(test)]
    walks: usize,
}

struct SubpackagePattern {
    walk: Walk,
    symlink_issue: Option<crate::source_links::SymlinkIssue>,
    deferred: Option<String>,
}

/// UnixGlob.checkPatternForError, without changing native.glob's dialect.
fn subpackages_pattern_error(text: &str) -> Option<String> {
    if text.is_empty() {
        return Some("pattern cannot be empty".to_owned());
    }
    if text.starts_with('/') {
        return Some("pattern cannot be absolute".to_owned());
    }
    for segment in text.split('/') {
        if segment.is_empty() {
            return Some("empty segment not permitted".to_owned());
        }
        if matches!(segment, "." | "..") {
            return Some(format!("segment '{segment}' not permitted"));
        }
        if segment.contains("**") && segment != "**" {
            return Some("recursive wildcard must be its own segment".to_owned());
        }
    }
    None
}

/// UnixGlob.removeExcludes has deliberately partial validation: literal
/// exclusions are exact removals, `head**/*tail` has a string fast path, and
/// only the remaining patterns are validated and matched segment-wise.
fn exclude_subpackages(paths: &mut BTreeSet<String>, excludes: &[String]) -> Result<(), String> {
    let wildcard_free = |text: &str| !text.contains(['*', '?']);
    let mut complex = Vec::new();
    for text in excludes {
        if wildcard_free(text) {
            paths.remove(text);
        } else if let Some((head, tail)) = text.split_once("**/*")
            && wildcard_free(head)
            && wildcard_free(tail)
        {
            paths.retain(|path| !(path.starts_with(head) && path.ends_with(tail)));
        } else {
            complex.push(text);
        }
    }
    for text in &complex {
        if let Some(error) = subpackages_pattern_error(text) {
            return Err(format!("{error} (in glob pattern '{text}')"));
        }
    }
    paths.retain(|path| {
        !complex
            .iter()
            .any(|text| crate::ignored::matches(text, path))
    });
    Ok(())
}

/// Bazel 9.3 native.subpackages: nearest package boundaries, using exactly the
/// same source-only, observed traversal and link policy as glob. No package
/// contents are evaluated, no files are substituted for package names.
#[allow(clippy::too_many_arguments)]
pub(crate) fn subpackages(
    root: &Path,
    package: &str,
    includes: &[String],
    excludes: &[String],
    allow_empty: bool,
    ignored: &crate::ignored::IgnoredSubdirectories,
    links: &crate::source_links::LinkPolicy,
    cache: &mut SubpackagesCache,
) -> Result<GlobOutcome, String> {
    // HybridGlobber.runAsync validates ALL includes before fetching any of
    // their results. Excludes are not validated until after empty-include errors.
    let patterns = includes
        .iter()
        .map(|text| Pattern::subpackages(text))
        .collect::<Result<Vec<_>, _>>()?;
    crate::workspace::package_build_file(root, package)?;
    let canonical_root = crate::observed_fs::canonicalize(root)
        .map_err(|error| format!("cannot resolve repository root {}: {error}", root.display()))?;
    let directory = canonical_root.join(package);
    let walker = Walker {
        canonical_root: &canonical_root,
        directory: &directory,
        package,
        exclude_directories: false,
        subpackages: true,
        excludes: &[],
        ignored,
        links,
    };
    let mut values = crate::source_links::FileValues::default();
    let mut results = BTreeSet::new();
    let mut symlink_issue = None;
    let mut deferred = None;
    for pattern in &patterns {
        let key = (pattern.text.to_owned(), links.clone());
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.patterns.entry(key.clone())
        {
            let mut issue = None;
            let mut error = None;
            let walk = walker.walk(pattern, &mut values, &mut issue, &mut error)?;
            #[cfg(test)]
            {
                cache.walks += 1;
            }
            entry.insert(SubpackagePattern {
                walk,
                symlink_issue: issue,
                deferred: error,
            });
        }
        let cached = &cache.patterns[&key];
        match &cached.walk {
            Walk::Io(error) => {
                let excluded = if excludes.is_empty() {
                    String::new()
                } else {
                    format!(" - [{}]", excludes.join(", "))
                };
                return Ok(GlobOutcome {
                    paths: Vec::new(),
                    io_error: Some(format!(
                        "error globbing [{}]{excluded} op=SUBPACKAGES: {error}",
                        includes.join(", ")
                    )),
                    symlink_issue: None,
                });
            }
            Walk::Done(paths) => {
                if !allow_empty && paths.is_empty() {
                    return Err(format!(
                        "subpackages pattern '{}' didn't match anything, but allow_empty is set to False (the default value)",
                        pattern.text
                    ));
                }
                results.extend(paths.iter().cloned());
            }
        }
        if symlink_issue.is_none() {
            symlink_issue = cached.symlink_issue.clone();
        }
        if deferred.is_none() {
            deferred = cached.deferred.clone();
        }
    }
    if let Some(error) = deferred {
        return Err(error);
    }
    exclude_subpackages(&mut results, excludes)?;
    if !allow_empty && results.is_empty() {
        return Err(
            "all subpackages in subpackages() have been excluded, but allow_empty is set to False "
                .to_owned(),
        );
    }
    Ok(GlobOutcome {
        paths: results.into_iter().collect(),
        io_error: None,
        symlink_issue,
    })
}

struct Walker<'a> {
    canonical_root: &'a Path,
    directory: &'a Path,
    package: &'a str,
    exclude_directories: bool,
    subpackages: bool,
    /// The exclude patterns of a `glob()` (none for `subpackages()`): the
    /// digests of its recorded listings leave out the regular files they
    /// remove ([`read_listing`]).
    excludes: &'a [String],
    ignored: &'a crate::ignored::IgnoredSubdirectories,
    links: &'a crate::source_links::LinkPolicy,
}

impl Walker<'_> {
    fn walk(
        &self,
        pattern: &Pattern<'_>,
        values: &mut crate::source_links::FileValues,
        symlink_issue: &mut Option<crate::source_links::SymlinkIssue>,
        deferred: &mut Option<String>,
    ) -> Result<Walk, String> {
        use crate::source_links::{FileKind, SymlinkIssue};
        let mut pending = vec![Pending {
            logical: self.directory.to_path_buf(),
            real: self.directory.to_path_buf(),
            anchor: self.canonical_root.to_path_buf(),
            host: false,
            relative: String::new(),
            listing: None,
        }];
        let mut result = BTreeSet::new();
        let mut host_entries = 0usize;
        while let Some(current) = pending.pop() {
            let mut entries = match current.listing {
                Some(entries) => entries,
                None => {
                    match read_listing(
                        &current.logical,
                        pattern,
                        &current.relative,
                        current.host,
                        self.excludes,
                    ) {
                        Ok(entries) => entries,
                        Err(error) => return Ok(Walk::Io(error)),
                    }
                }
            };
            if current.host {
                host_entries += entries.len();
                if host_entries > MAX_HOST_ENTRIES {
                    return Err(format!(
                        "glob pattern '{}' visits more than {MAX_HOST_ENTRIES} entries below symlinked host directories in //{} (native safety cap; Bazel has none)",
                        pattern.text, self.package
                    ));
                }
            }
            entries.sort_by_key(|entry| entry.file_name());
            let mut subdirectories = Vec::new();
            for entry in entries {
                let name = entry.file_name().into_string().map_err(|_| {
                    format!(
                        "unsupported non-UTF-8 glob entry in {}",
                        current.logical.display()
                    )
                })?;
                let path = if current.relative.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", current.relative)
                };
                let state = pattern.states(&path);
                let direct = state[state.len() - 1];
                let descend = state[..state.len() - 1].iter().any(|v| *v);
                if !direct && !descend {
                    continue;
                }
                let kind = entry.file_type().map_err(|error| {
                    format!(
                        "cannot inspect glob entry {}: {error}",
                        entry.path().display()
                    )
                })?;
                if (kind.is_dir() || kind.is_symlink())
                    && matches!(name.as_str(), ".git" | ".direnv" | "bazel-rs-out")
                {
                    continue;
                }
                // The convenience symlinks (`bazel-bin`, `bazel-out`, …
                // into an output base's execroot) are neither results nor
                // traversed; the Glob projection already left them out of
                // the listing (crate::convenience_symlinks).
                if kind.is_symlink()
                    && crate::convenience_symlinks::is_convenience_link(
                        &current.logical,
                        std::ffi::OsStr::new(&name),
                    )
                {
                    continue;
                }
                let logical = current.logical.join(&name);
                let (is_directory, is_file, real, anchor, host) = if kind.is_symlink() {
                    // UnixGlob.processSymlink: statIfFound(FOLLOW) on the
                    // logical path; a missing target is skipped.
                    let metadata = match crate::observed_fs::metadata(&logical) {
                        Ok(metadata) => metadata,
                        Err(error)
                            if error.kind() == io::ErrorKind::NotFound
                                || error.kind() == io::ErrorKind::NotADirectory =>
                        {
                            continue;
                        }
                        Err(error) => return Ok(Walk::Io(jni_error(&logical, &error))),
                    };
                    // An ignored directory link is neither a result nor
                    // traversed (GlobCache.globCacheShouldTraverseDirectory),
                    // so nothing is read through it: skip it before the native
                    // link policy (e.g. `bazel-*` convenience links listed in
                    // .bazelignore or REPO.bazel ignore_directories()).
                    if metadata.is_dir() && !self.subpackages {
                        let repository_path = if self.package.is_empty() {
                            path.clone()
                        } else {
                            format!("{}/{path}", self.package)
                        };
                        if self.ignored.matching_entry(&repository_path).is_some() {
                            continue;
                        }
                    }
                    let real = match crate::observed_fs::canonicalize(&logical) {
                        Ok(real) => real,
                        Err(error) => return Ok(Walk::Io(jni_error(&logical, &error))),
                    };
                    // The Skyframe glob's "more strict than necessary" check
                    // for directory links a wildcard reaches.
                    if metadata.is_dir()
                        && symlink_issue.is_none()
                        && pattern.reached_by_wildcard(&path)
                        && let Ok(value) = values.get(&logical)
                        && value.kind == FileKind::Directory
                        && let Some(chain) = &value.ancestor_expansion
                    {
                        *symlink_issue = Some(SymlinkIssue::InfiniteExpansion(chain.clone()));
                    }
                    let Some(anchor) = self.links.anchor(self.canonical_root, &real) else {
                        // A later materialization could own the target: a
                        // worker leaves the decision to the coordinator.
                        if crate::repository_demand::no_demand_active() {
                            return Err(crate::repository_demand::order_dependent(&format!(
                                "glob symlink {}",
                                entry.path().display()
                            )));
                        }
                        return Err(format!(
                            "glob symlink {} resolves to {}, outside its repository root {} (native glob follows links only within the repository, into repositories materialized in this invocation, or for repository-rule-generated repositories into host paths outside the repository store)",
                            entry.path().display(),
                            real.display(),
                            self.canonical_root.display()
                        ));
                    };
                    // A link into another live repository root taints the
                    // analysis snapshot (whether it is materialized depends
                    // on the run); store trees, the main repository and
                    // plain host paths resolve the same in any order
                    // (PLAN-L2 update 1 §(c)).
                    let host_hop = anchor == real
                        && !self.links.others.iter().any(|(_, root)| *root == anchor);
                    if let Some(taint) =
                        self.links.hop_taint(self.canonical_root, &anchor, host_hop)
                    {
                        // Whether that root is materialized depends on the
                        // run: a worker leaves the decision to the
                        // coordinator.
                        if crate::repository_demand::no_demand_active() {
                            return Err(crate::repository_demand::order_dependent(&format!(
                                "glob symlink {}",
                                entry.path().display()
                            )));
                        }
                        crate::observed_fs::taint(taint, || {
                            format!("glob link {} -> {}", logical.display(), real.display())
                        });
                    }
                    let host = current.host || anchor == real;
                    (metadata.is_dir(), metadata.is_file(), real, anchor, host)
                } else {
                    (
                        kind.is_dir(),
                        kind.is_file(),
                        current.real.join(&name),
                        current.anchor.clone(),
                        current.host,
                    )
                };
                if is_directory {
                    let repository_path = if self.package.is_empty() {
                        path.clone()
                    } else {
                        format!("{}/{path}", self.package)
                    };
                    // GlobCache.globCacheShouldTraverseDirectory: ignored
                    // directories, then subpackages; the native store is skipped.
                    let ignored = self.ignored.matching_entry(&repository_path).is_some();
                    if (ignored && !self.subpackages) || self.links.skips(&anchor, &real) {
                        continue;
                    }
                    // UnixGlob.reallyGlob (vfs/UnixGlob.java:778-797) reads a
                    // directory whose next pattern component has a wildcard
                    // *before* asking whether to traverse it; that readdir's
                    // IOException is the legacy globber's error even for a
                    // subpackage, and its dirents answer the BUILD lookup.
                    // (Bazel reads ignored directories too; native does not.)
                    let listing = if descend && pattern.wildcard_next(&state) {
                        match read_listing(&logical, pattern, &path, host, self.excludes) {
                            Ok(entries) => Some(entries),
                            Err(error) => return Ok(Walk::Io(error)),
                        }
                    } else {
                        None
                    };
                    // GlobCache.isSubPackage asks PathPackageLocator
                    // .getPackageBuildFileNullable (pkgcache/PathPackageLocator
                    // .java:83-96), which only looks for a BUILD file: a
                    // directory whose name is no valid package name is a
                    // boundary too (paired capture tests/fixtures/label_syntax).
                    // FILES globs never ask for a directory that is only a
                    // result (GlobCache.java:362-372).
                    // A --deleted_packages package is no boundary
                    // (PackageLookupValue.DELETED_PACKAGE_VALUE.packageExists()).
                    if (descend || !self.exclude_directories)
                        && !crate::ignored::is_deleted_directory(&logical)
                        && is_subpackage(&logical, listing.as_deref(), deferred)
                    {
                        // GlobCache.GlobUnixPathDiscriminator: SUBPACKAGES
                        // includes the boundary itself, never anything below.
                        // Its include predicate does NOT check ignored dirs:
                        // even an ignored boundary is returned if it matches.
                        if self.subpackages && direct {
                            result.insert(path);
                        }
                        continue;
                    }
                    if ignored {
                        continue;
                    }
                    if descend {
                        subdirectories.push(Pending {
                            logical,
                            real,
                            anchor,
                            host,
                            relative: path.clone(),
                            listing,
                        });
                    }
                    if self.exclude_directories || self.subpackages {
                        continue;
                    }
                } else if self.subpackages {
                    continue;
                } else if !is_file {
                    if direct {
                        return Err(format!(
                            "unsupported glob file type: {}",
                            entry.path().display()
                        ));
                    }
                    continue;
                }
                if direct && (is_directory || pattern.matches_file(&path)) {
                    result.insert(path);
                }
            }
            // Depth-first in name order.
            pending.extend(subdirectories.into_iter().rev());
        }
        Ok(Walk::Done(result))
    }
}

/// A subpackage: Bazel's package locator follows links
/// (`FileValue.isFile()`, PackageLookupFunction.java:321), so a BUILD link to
/// a file counts, a dangling or directory BUILD does not. MODULE.bazel,
/// REPO.bazel and WORKSPACE files are no boundaries.
///
/// Like the legacy globber's lookup (PathPackageLocator.getFilePath,
/// pkgcache/PathPackageLocator.java:275-294, through
/// DefaultSyscallCache.getType, skyframe/DefaultSyscallCache.java:194-251),
/// the directory's `listing` from UnixGlob's early readdir answers when there
/// is one (only a BUILD symlink is statted), any other lookup is a followed
/// stat, and an I/O error is "Treat[ed] as a missing file": the legacy globber
/// goes on (and may fail later, e.g. with `ELOOP` deeper in an ancestor
/// recursion, which then is the package's error). The first such error is
/// kept in `deferred`: Bazel's Skyframe glob looks the subpackage up again
/// after a successful legacy glob and fails there (a BUILD symlink cycle is
/// `Symlink cycle detected while trying to find BUILD file`), which native
/// does not model and so reports as its own error.
fn is_subpackage(
    directory: &Path,
    listing: Option<&[crate::observed_fs::DirEntry]>,
    deferred: &mut Option<String>,
) -> bool {
    let mut followed_file = |path: &Path| match crate::observed_fs::metadata(path) {
        Ok(metadata) => metadata.is_file(),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.kind() == io::ErrorKind::NotADirectory =>
        {
            false
        }
        Err(error) => {
            deferred.get_or_insert_with(|| {
                format!("cannot inspect glob boundary {}: {error}", path.display())
            });
            false
        }
    };
    ["BUILD.bazel", "BUILD"].into_iter().any(|marker| {
        let path = directory.join(marker);
        let Some(entries) = listing else {
            return followed_file(&path);
        };
        entries
            .iter()
            .find(|entry| entry.file_name() == marker)
            .is_some_and(|entry| match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_file(),
                _ => followed_file(&path),
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ignored::IgnoredSubdirectories;
    use crate::source_links::LinkPolicy;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn none() -> IgnoredSubdirectories {
        IgnoredSubdirectories::default()
    }

    /// The package-level result of one glob() call: Bazel's package errors
    /// for I/O errors and Skyframe symlink issues.
    #[allow(clippy::too_many_arguments)]
    fn glob(
        root: &Path,
        package: &str,
        includes: &[String],
        excludes: &[String],
        exclude_directories: bool,
        allow_empty: bool,
        ignored: &IgnoredSubdirectories,
        links: &LinkPolicy,
    ) -> Result<Vec<String>, String> {
        let outcome = super::glob(
            root,
            package,
            includes,
            excludes,
            exclude_directories,
            allow_empty,
            ignored,
            links,
        )?;
        if let Some(error) = outcome.io_error {
            return Err(format!("no such package '{package}': {error}"));
        }
        if let Some(issue) = outcome.symlink_issue {
            return Err(symlink_issue_error(&issue, package));
        }
        Ok(outcome.paths)
    }

    fn ignoring(prefixes: &[&str], patterns: &[&str]) -> IgnoredSubdirectories {
        IgnoredSubdirectories::new(strings(prefixes), strings(patterns))
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let path = crate::test_temp::root().join(format!(
                "bazel-rs-glob-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            let temp = Self(path);
            temp.file("BUILD");
            temp
        }

        fn file(&self, path: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "not parsed by glob").unwrap();
        }

        fn run(
            &self,
            includes: &[&str],
            excludes: &[&str],
            dirs: bool,
            empty: bool,
        ) -> Result<Vec<String>, String> {
            glob(
                &self.0,
                "",
                &strings(includes),
                &strings(excludes),
                dirs,
                empty,
                &IgnoredSubdirectories::default(),
                &LinkPolicy::default(),
            )
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn subpackages_share_include_walks_across_excludes_and_empty_policies() {
        let temp = Temp::new();
        temp.file("a/BUILD");
        temp.file("a/deep/BUILD");
        temp.file("unowned/b/BUILD.bazel");
        let mut cache = SubpackagesCache::default();
        for (includes, excludes, empty, expected) in [
            (vec!["**"], vec![], false, vec!["a", "unowned/b"]),
            (vec!["**", "**"], vec!["a"], false, vec!["unowned/b"]),
            (vec!["**"], vec!["**"], true, vec![]),
        ] {
            let result = subpackages(
                &temp.0,
                "",
                &strings(&includes),
                &strings(&excludes),
                empty,
                &none(),
                &LinkPolicy::default(),
                &mut cache,
            )
            .unwrap();
            assert_eq!(result.paths, expected);
            assert_eq!(cache.walks, 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn subpackages_do_not_scan_unmatched_trees_or_cross_boundaries() {
        let temp = Temp::new();
        temp.file("a/BUILD");
        temp.file("unowned/b/BUILD");
        std::os::unix::fs::symlink("loop", temp.0.join("a/loop")).unwrap();
        std::os::unix::fs::symlink("loop", temp.0.join("unowned/loop")).unwrap();
        let result = subpackages(
            &temp.0,
            "",
            &strings(&["a/**"]),
            &[],
            false,
            &none(),
            &LinkPolicy::default(),
            &mut SubpackagesCache::default(),
        )
        .unwrap();
        assert_eq!(result.paths, ["a"]);
        assert_eq!(result.io_error, None);
    }

    #[test]
    fn subpackages_exclude_fast_paths_are_bazels_partial_validation() {
        let mut paths = strings(&["a", ".hidden", "aa", "b/x", "b/.hidden"])
            .into_iter()
            .collect();
        exclude_subpackages(
            &mut paths,
            &strings(&["**/*hidden", "?", "bad//literal", "../**/*x"]),
        )
        .unwrap();
        assert_eq!(paths, strings(&["aa", "b/x"]).into_iter().collect());
        let error = exclude_subpackages(&mut paths, &strings(&["bad//*x"])).unwrap_err();
        assert_eq!(
            error,
            "empty segment not permitted (in glob pattern 'bad//*x')"
        );
    }

    #[test]
    fn component_wildcards_substrings_case_and_unicode() {
        for (pattern, name, expected) in [
            ("*", "", true),
            ("a*b", "ab", true),
            ("a*b", "axyzb", true),
            ("a*b", "axby", false),
            ("*ab*bc", "ababc", true),
            ("a*b*c", "abc", true),
            ("a*b*c", "axbycz", false),
            ("*", ".hidden", true),
            ("*.rs", ".hidden.rs", false),
            (".*.rs", ".hidden.rs", true),
            ("*.rs", "Main.RS", false),
            ("é*界", "é世界", true),
            ("*é", "世界é", true),
            ("abc", "abc", true),
            ("abc", "ab", false),
        ] {
            assert_eq!(
                component_matches(pattern, name),
                expected,
                "{pattern:?} {name:?}"
            );
        }
    }

    #[test]
    fn recursive_components_match_zero_or_many_components() {
        for (pattern, path, expected) in [
            ("**/a.rs", "a.rs", true),
            ("**/a.rs", "x/y/a.rs", true),
            ("x/**/a.rs", "x/a.rs", true),
            ("x/**/a.rs", "x/y/z/a.rs", true),
            ("*/a.rs", "x/y/a.rs", false),
            ("*.rs", "x/a.rs", false),
            ("x/**", "x", true),
            ("**/**/a", "a", true),
            ("**/x/**/a", "y/x/z/a", true),
            ("**/x/**/a", "y/z/a", false),
        ] {
            assert_eq!(
                Pattern::parse(pattern).unwrap().matches(path),
                expected,
                "{pattern} {path}"
            );
        }
    }

    #[test]
    fn invalid_and_unsupported_patterns_are_errors_even_in_excludes() {
        let temp = Temp::new();
        temp.file("a");
        let everything = temp.run(&["*"], &[], true, true).unwrap();
        for pattern in [
            "", "/x", "a/", "a//b", ".", "..", "a/../b", "./a", "a/./b", "a**", "***", "**x/a",
            "a?", "[ab]", "{a,b}", "a\\b", "C:/x", "a\0b", "a\nb",
        ] {
            assert!(
                temp.run(&[pattern], &[], true, true).is_err(),
                "{pattern:?}"
            );
            // UnixGlob.removeExcludes never validates an exclusion: one with
            // an empty, `.` or `..` segment matches nothing (B76); the
            // unsupported dialects stay explicit errors.
            let never = pattern.split('/').any(|s| matches!(s, "" | "." | ".."));
            let excluded = temp.run(&["*"], &[pattern], true, true);
            if never {
                assert_eq!(excluded.unwrap(), everything, "{pattern:?}");
            } else {
                assert!(excluded.is_err(), "{pattern:?}");
            }
        }
    }

    #[test]
    fn sorted_unique_hidden_files_and_exclusions() {
        let temp = Temp::new();
        for path in [
            "z.rs",
            "a.rs",
            "Main.RS",
            ".hidden.rs",
            "x/b.rs",
            "x/.dot.rs",
            "x/n/c.rs",
        ] {
            temp.file(path);
        }
        assert_eq!(
            temp.run(
                &["**/*.rs", ".*.rs", "*.rs", "a.rs"],
                &["x/**/.dot.rs", "**/c.rs"],
                true,
                false
            )
            .unwrap(),
            [".hidden.rs", "a.rs", "x/b.rs", "z.rs"]
        );
        assert_eq!(
            temp.run(&["*.rs"], &[], true, false).unwrap(),
            ["a.rs", "z.rs"]
        );
    }

    #[test]
    fn hidden_directory_matching_follows_bazel_compound_pattern_rule() {
        let temp = Temp::new();
        temp.file(".hidden/a.rs");
        temp.file(".hidden/.dot.rs");
        assert_eq!(
            temp.run(&["*/*.rs"], &[], true, false).unwrap(),
            [".hidden/a.rs"]
        );
        assert_eq!(
            temp.run(&["**/.*.rs"], &[], true, false).unwrap(),
            [".hidden/.dot.rs"]
        );
        assert!(
            temp.run(&["*hidden/*.rs"], &[], true, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn trailing_recursive_includes_require_a_directory_prefix() {
        let temp = Temp::new();
        temp.file("plain");
        temp.file("dir/child");
        for pattern in ["plain/**", "plain/**/**", "**/plain/**"] {
            for exclude_directories in [true, false] {
                assert!(
                    temp.run(&[pattern], &[], exclude_directories, true)
                        .unwrap()
                        .is_empty(),
                    "{pattern}"
                );
                assert!(
                    temp.run(&[pattern], &[], exclude_directories, false)
                        .unwrap_err()
                        .contains("didn't match anything"),
                    "{pattern}"
                );
            }
        }
        assert_eq!(
            temp.run(&["dir/**"], &[], false, false).unwrap(),
            ["dir", "dir/child"]
        );
        assert_eq!(
            temp.run(&["*/**"], &[], true, false).unwrap(),
            ["dir/child"]
        );
        for pattern in ["**", "**/*", "**/**"] {
            assert_eq!(
                temp.run(&[pattern], &[], true, false).unwrap(),
                ["BUILD", "dir/child", "plain"],
                "{pattern}"
            );
        }
        // Exclusions remain path filters: unlike include traversal, their
        // zero-component recursive suffix does not require a directory.
        assert_eq!(
            temp.run(&["**"], &["plain/**"], true, false).unwrap(),
            ["BUILD", "dir/child"]
        );
        assert_eq!(
            temp.run(&["**"], &["dir/**"], false, false).unwrap(),
            ["BUILD", "plain"]
        );
        assert_eq!(
            temp.run(&["**"], &["dir/*"], false, false).unwrap(),
            ["BUILD", "dir", "plain"]
        );
    }

    #[test]
    fn exclusions_match_hidden_names_without_include_discovery_restrictions() {
        let temp = Temp::new();
        for path in [
            ".hidden.txt",
            "visible.txt",
            "nested/.hidden.txt",
            ".dir/.hidden.txt",
            ".dir/visible.txt",
            "keep.rs",
        ] {
            temp.file(path);
        }
        assert_eq!(
            temp.run(&["*"], &["**/*.txt"], true, true).unwrap(),
            ["BUILD", "keep.rs"]
        );
        assert_eq!(
            temp.run(&["**"], &["**/*.txt"], true, false).unwrap(),
            ["BUILD", "keep.rs"]
        );
        assert_eq!(
            temp.run(&["*"], &["*.txt"], true, false).unwrap(),
            ["BUILD", "keep.rs"]
        );
        assert_eq!(
            temp.run(&["**/*.txt"], &[], true, false).unwrap(),
            [".dir/visible.txt", "visible.txt"]
        );
        assert_eq!(
            temp.run(&[".dir/**"], &["*dir/**"], false, true).unwrap(),
            Vec::<String>::new()
        );
        assert!(
            temp.run(&[".hidden.txt"], &["**/*.txt"], true, false)
                .unwrap_err()
                .contains("have been excluded")
        );
    }

    #[test]
    fn package_relative_and_package_validation() {
        let temp = Temp::new();
        temp.file("p/BUILD.bazel");
        temp.file("p/a.txt");
        temp.file("outside.txt");
        assert_eq!(
            glob(
                &temp.0,
                "p",
                &strings(&["*.txt"]),
                &[],
                true,
                false,
                &none(),
                &LinkPolicy::default()
            )
            .unwrap(),
            ["a.txt"]
        );
        for package in ["../p", "p/..", "/p", "p//x", "p/.", "missing"] {
            assert!(
                glob(
                    &temp.0,
                    package,
                    &[],
                    &[],
                    true,
                    true,
                    &none(),
                    &LinkPolicy::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn directories_and_empty_directories_are_optional_but_root_is_never_returned() {
        let temp = Temp::new();
        fs::create_dir_all(temp.0.join("empty")).unwrap();
        temp.file("dir/file");
        assert_eq!(
            temp.run(&["**"], &[], true, false).unwrap(),
            ["BUILD", "dir/file"]
        );
        assert_eq!(
            temp.run(&["**"], &[], false, false).unwrap(),
            ["BUILD", "dir", "dir/file", "empty"]
        );
        assert!(temp.run(&["empty"], &[], true, false).is_err());
        assert_eq!(temp.run(&["empty"], &[], false, false).unwrap(), ["empty"]);
    }

    #[test]
    fn allow_empty_checks_each_include_then_combined_exclusions() {
        let temp = Temp::new();
        temp.file("a.txt");
        assert!(
            temp.run(&["a.txt", "missing"], &[], true, false)
                .unwrap_err()
                .contains("missing")
        );
        assert!(
            temp.run(&["*.txt"], &["a.txt"], true, false)
                .unwrap_err()
                .contains("have been excluded")
        );
        assert!(temp.run(&[], &[], true, false).is_err());
        assert!(temp.run(&[], &[], true, true).unwrap().is_empty());
        assert!(temp.run(&["missing"], &[], true, true).unwrap().is_empty());
        assert_eq!(
            temp.run(&["a.txt", "BUILD"], &["a.txt"], true, false)
                .unwrap(),
            ["BUILD"]
        );
    }

    #[test]
    fn only_build_files_and_reserved_trees_are_boundaries() {
        let temp = Temp::new();
        for (index, marker) in [
            "BUILD",
            "BUILD.bazel",
            "MODULE.bazel",
            "REPO.bazel",
            "WORKSPACE",
            "WORKSPACE.bazel",
        ]
        .iter()
        .enumerate()
        {
            temp.file(&format!("boundary{index}/{marker}"));
            temp.file(&format!("boundary{index}/deep/source.rs"));
        }
        for name in [".git", ".direnv", "bazel-rs-out"] {
            temp.file(&format!("{name}/generated.rs"));
            temp.file(&format!("src/{name}/generated.rs"));
        }
        temp.file("src/good.rs");
        // Bazel 9.3 has no nested repositories: MODULE.bazel, REPO.bazel and
        // WORKSPACE files are ordinary sources (LocalRepositoryLookupFunction).
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            [
                "boundary2/deep/source.rs",
                "boundary3/deep/source.rs",
                "boundary4/deep/source.rs",
                "boundary5/deep/source.rs",
                "src/good.rs"
            ]
        );
        assert_eq!(
            temp.run(&["boundary2/*"], &[], true, false).unwrap(),
            ["boundary2/MODULE.bazel"]
        );
        assert!(
            temp.run(&["boundary0/**"], &[], false, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn blocked_store_prefixes_are_skipped_unless_they_own_the_root() {
        let temp = Temp::new();
        temp.file("cache/repositories/trees/x/BUILD.bazel");
        temp.file("cache/repositories/trees/x/data.rs");
        temp.file("cache/repositories/trees/.stage-1/f.rs");
        temp.file("src/a.rs");
        let root = canonical(&temp);
        let policy = LinkPolicy {
            blocked: vec![root.join("cache")],
            ..LinkPolicy::default()
        };
        let run = |root: &Path, policy: &LinkPolicy| {
            glob(
                root,
                "",
                &strings(&["**/*.rs"]),
                &[],
                true,
                true,
                &none(),
                policy,
            )
        };
        assert_eq!(run(&temp.0, &policy).unwrap(), ["src/a.rs"]);
        assert_eq!(
            run(&temp.0, &LinkPolicy::default()).unwrap(),
            ["cache/repositories/trees/.stage-1/f.rs", "src/a.rs"]
        );
        // A repository inside the store globs its own tree.
        assert_eq!(
            run(&root.join("cache/repositories/trees/x"), &policy).unwrap(),
            ["data.rs"]
        );
    }

    #[test]
    fn glob_boundaries_are_build_files_whatever_the_directory_name() {
        let temp = Temp::new();
        // Valid package names with punctuation and spaces are subpackages.
        temp.file("(group)/BUILD");
        temp.file("(group)/page.rs");
        temp.file("with space/BUILD");
        temp.file("with space/a b.rs");
        // So is a directory whose name is no valid package name.
        temp.file("café/BUILD");
        temp.file("café/x.rs");
        temp.file("a:b/BUILD");
        temp.file("a:b/y.rs");
        // Without a BUILD file, any of them is globbed into.
        temp.file("dé/z (1).rs");
        temp.file("plain dir/w.rs");
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            ["dé/z (1).rs", "plain dir/w.rs"]
        );
    }

    #[test]
    fn marker_directories_do_not_create_boundaries() {
        let temp = Temp::new();
        temp.file("src/BUILD/source.rs");
        temp.file("src/WORKSPACE/source.rs");
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            ["src/BUILD/source.rs", "src/WORKSPACE/source.rs"]
        );
    }

    fn canonical(temp: &Temp) -> PathBuf {
        fs::canonicalize(&temp.0).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn file_directory_and_dangling_links_are_followed_like_bazel() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("src/a.rs");
        temp.file("src/deep/b.rs");
        symlink(temp.0.join("src/a.rs"), temp.0.join("alias.rs")).unwrap();
        symlink("src", temp.0.join("dirlink")).unwrap();
        symlink("missing", temp.0.join("dangling.rs")).unwrap();
        symlink("src/missing", temp.0.join("dangling-dir")).unwrap();
        symlink(&temp.0, temp.0.join("bazel-rs-out")).unwrap();
        // Results use the link's own path, sorted.
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            [
                "alias.rs",
                "dirlink/a.rs",
                "dirlink/deep/b.rs",
                "src/a.rs",
                "src/deep/b.rs"
            ]
        );
        assert_eq!(
            temp.run(&["*"], &[], false, false).unwrap(),
            ["BUILD", "alias.rs", "dirlink", "src"]
        );
        assert_eq!(
            temp.run(&["*"], &[], true, false).unwrap(),
            ["BUILD", "alias.rs"]
        );
        // Dangling links are silently skipped, even literally named.
        assert!(
            temp.run(&["dangling.rs"], &[], true, false)
                .unwrap_err()
                .contains("didn't match anything")
        );
        assert!(
            temp.run(&["dangling-dir/**"], &[], false, true)
                .unwrap()
                .is_empty()
        );
        // Exclusions filter followed results.
        assert_eq!(
            temp.run(&["**/*.rs"], &["dirlink/**"], true, false)
                .unwrap(),
            ["alias.rs", "src/a.rs", "src/deep/b.rs"]
        );
        // A trailing ** through a file link matches nothing, as for files.
        assert!(
            temp.run(&["alias.rs/**"], &[], true, true)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycles_are_legacy_globbing_io_errors_even_when_excluded() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("src/a.rs");
        symlink("loop", temp.0.join("loop")).unwrap();
        let root = canonical(&temp);
        // UnixGlob's statIfFound fails in the kernel; the package fails with
        // StarlarkNativeModule's `error globbing` text, includes/excludes and
        // operation included (StarlarkNativeModule.java:851-876).
        for (includes, excludes, dirs, empty, shown) in [
            (&["*"][..], &[][..], true, true, "[*] op=FILES"),
            (&["**/*.rs"][..], &[][..], true, false, "[**/*.rs] op=FILES"),
            (
                &["*"][..],
                &["loop"][..],
                true,
                true,
                "[*] - [loop] op=FILES",
            ),
            (
                &["l*", "src/*"][..],
                &["**"][..],
                false,
                true,
                "[l*, src/*] - [**] op=FILES_AND_DIRS",
            ),
            (&["loop"][..], &[][..], true, true, "[loop] op=FILES"),
        ] {
            assert_eq!(
                temp.run(includes, excludes, dirs, empty).unwrap_err(),
                format!(
                    "no such package '': error globbing {shown}: [unix_jni.cc:382] {}/loop (Too many levels of symbolic links)",
                    root.display()
                ),
                "{includes:?} {excludes:?}"
            );
        }
        // A link no include reaches is never statted.
        assert_eq!(
            temp.run(&["src/*"], &[], true, false).unwrap(),
            ["src/a.rs"]
        );
        // An earlier include's allow_empty failure precedes a later I/O error
        // (GlobCache.globUnsorted, one pattern at a time).
        assert!(
            temp.run(&["missing", "*"], &[], true, false)
                .unwrap_err()
                .starts_with("glob pattern 'missing' didn't match anything")
        );
        // Two-link cycles: the first link in name order (Bazel reports
        // whichever concurrent stat fails first).
        temp.file("p/BUILD");
        symlink("b", temp.0.join("p/a")).unwrap();
        symlink("a", temp.0.join("p/b")).unwrap();
        assert_eq!(
            glob(
                &temp.0,
                "p",
                &strings(&["*"]),
                &[],
                true,
                true,
                &none(),
                &LinkPolicy::default(),
            )
            .unwrap_err(),
            format!(
                "no such package 'p': error globbing [*] op=FILES: [unix_jni.cc:382] {}/p/a (Too many levels of symbolic links)",
                root.display()
            )
        );
        // A link to its own descendant loops in the kernel too.
        fs::remove_file(temp.0.join("loop")).unwrap();
        symlink("down/x", temp.0.join("down")).unwrap();
        assert!(
            temp.run(&["*"], &[], true, true)
                .unwrap_err()
                .ends_with("/down (Too many levels of symbolic links)")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_links_are_skyframe_expansions_or_legacy_recursion_errors() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("p/BUILD");
        temp.file("p/sub/a.rs");
        symlink(".", temp.0.join("p/up")).unwrap();
        symlink("..", temp.0.join("p/sub/back")).unwrap();
        let root = canonical(&temp);
        let run = |includes: &[&str], excludes: &[&str]| {
            glob(
                &temp.0,
                "p",
                &strings(includes),
                &strings(excludes),
                true,
                true,
                &none(),
                &LinkPolicy::default(),
            )
        };
        // A link to the package directory: the legacy globber does not
        // descend (a subpackage), the Skyframe glob reports the expansion,
        // "more strict than necessary" even for a single-level wildcard.
        let up = format!(
            "no such package 'p': Symlink issue while evaluating globs: Infinite symlink expansion: {0}/p/up- > {0}/p",
            root.display()
        );
        for includes in [&["**"][..], &["*"][..], &["u*/x"][..]] {
            assert_eq!(run(includes, &[]).unwrap_err(), up, "{includes:?}");
        }
        assert_eq!(run(&["*"], &["up"]).unwrap_err(), up);
        // A literal component is a plain FileValue lookup: no ancestor check.
        assert!(run(&["up"], &[]).unwrap().is_empty());
        assert_eq!(run(&["sub/*.rs"], &[]).unwrap(), ["sub/a.rs"]);
        let back = format!(
            "no such package 'p': Symlink issue while evaluating globs: Infinite symlink expansion: {0}/p/sub/back- > {0}/p",
            root.display()
        );
        assert_eq!(run(&["sub/*"], &[]).unwrap_err(), back);
        fs::remove_file(temp.0.join("p/up")).unwrap();
        fs::remove_file(temp.0.join("p/sub/back")).unwrap();
        // A link to an ancestor without a BUILD file: the legacy globber
        // recurses until the kernel refuses a path, normally at the 41st
        // link (MAXSYMLINKS 40). Under concurrent renames anywhere on the
        // host (other tests publishing atomically) Linux may refuse earlier:
        // a `..` step of an RCU path walk fails with -ECHILD when the global
        // rename_lock sequence changed, and the ref-walk retry keeps the
        // links the RCU attempt already counted (total_link_count), so a
        // path of j links fails once j + (links counted before the retry,
        // at most j) exceeds 40, i.e. at j >= 21. Bazel's JNI calls see the
        // same kernel behaviour; the exact depth is not a property of glob.
        // So the refusal is the stat of a link (`.../up`, j <= 41), or, early,
        // the readdir of a directory the 40-link stat reached (`.../up` or
        // `.../up/b`, j <= 40): Bazel reads both before checking for a BUILD
        // file, a check whose I/O errors are no errors (is_subpackage).
        temp.file("p/a/b/x.rs");
        symlink("..", temp.0.join("p/a/b/up")).unwrap();
        let error = run(&["**/x.rs"], &[]).unwrap_err();
        let prefix = "no such package 'p': error globbing [**/x.rs] op=FILES: [unix_jni.cc:";
        let chain = format!("] {}/p/a/b/up", root.display());
        let refusal = error
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(" (Too many levels of symbolic links)"))
            .and_then(|rest| rest.split_once(&chain))
            .and_then(|(line, rest)| {
                let (rest, tail) = match rest.strip_suffix("/b") {
                    Some(rest) => (rest, "/b"),
                    None => (rest, ""),
                };
                let count = rest.len() / "/b/up".len();
                (rest == "/b/up".repeat(count)).then_some((line, count, tail))
            });
        assert!(
            refusal.is_some_and(|(line, count, tail)| match (line, tail) {
                ("382", "") => (20..=40).contains(&count),
                ("562", "" | "/b") => (20..=39).contains(&count),
                _ => false,
            }),
            "{error}"
        );
        // Literal and single-level patterns through it do not recurse.
        assert_eq!(run(&["a/b/up/b/x.rs"], &[]).unwrap(), ["a/b/up/b/x.rs"]);
        // A link into a sibling's descendant is finite.
        fs::remove_file(temp.0.join("p/a/b/up")).unwrap();
        symlink("sub", temp.0.join("p/side")).unwrap();
        assert_eq!(
            run(&["**/*.rs"], &[]).unwrap(),
            ["a/b/x.rs", "side/a.rs", "sub/a.rs"]
        );
    }

    #[cfg(unix)]
    // Linux only: Linux errno numbers and non-UTF-8 names (APFS refuses them).
    #[cfg(target_os = "linux")]
    #[test]
    fn boundary_lookup_errors_are_no_legacy_globber_errors() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = Temp::new();
        let root = canonical(&temp);
        temp.file("d/x.rs");
        symlink("BUILD", temp.0.join("d/BUILD")).unwrap();
        // Paired with Bazel 9.3: the BUILD lookup's ELOOP is a missing BUILD
        // file to the legacy globber, which goes on into d and fails statting
        // the BUILD link as a `**` dirent.
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, true).unwrap_err(),
            format!(
                "no such package '': error globbing [**/*.rs] op=FILES: [unix_jni.cc:382] {}/d/BUILD (Too many levels of symbolic links)",
                root.display()
            )
        );
        // Without a legacy error Bazel's Skyframe glob reports the lookup
        // (`Symlink cycle detected while trying to find BUILD file`), which
        // native reports as its own error.
        assert_eq!(
            temp.run(&["*/*.rs"], &[], true, true).unwrap_err(),
            format!(
                "cannot inspect glob boundary {}/d/BUILD: Too many levels of symbolic links (os error 40)",
                root.display()
            )
        );
        fs::remove_file(temp.0.join("d/BUILD")).unwrap();
        // An unreadable directory fails UnixGlob's early readdir (opendir,
        // unix_jni.cc:562; paired with Bazel 9.3) before its BUILD lookup.
        temp.file("locked/z.rs");
        let locked = temp.0.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read_dir(&locked).is_err();
        let error = temp.run(&["**/*.rs"], &[], true, true);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if unreadable {
            assert_eq!(
                error.unwrap_err(),
                format!(
                    "no such package '': error globbing [**/*.rs] op=FILES: [unix_jni.cc:562] {}/locked (Permission denied)",
                    root.display()
                )
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_directories_with_build_files_are_subpackages() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("other/BUILD");
        temp.file("other/x.rs");
        temp.file("plain/y.rs");
        symlink("other", temp.0.join("pkglink")).unwrap();
        symlink("plain", temp.0.join("dirlink")).unwrap();
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            ["dirlink/y.rs", "plain/y.rs"]
        );
        assert_eq!(
            temp.run(&["**"], &[], false, false).unwrap(),
            ["BUILD", "dirlink", "dirlink/y.rs", "plain", "plain/y.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_markers_follow_their_targets() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("nested/source.rs");
        temp.file("marked/source.rs");
        temp.file("real-build");
        symlink("missing", temp.0.join("nested/BUILD")).unwrap();
        symlink("../real-build", temp.0.join("marked/BUILD")).unwrap();
        // PackageLookupFunction: a dangling BUILD link is no BUILD file.
        assert_eq!(
            temp.run(&["**/*.rs"], &[], true, false).unwrap(),
            ["nested/source.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn link_targets_follow_the_shared_policy() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let outside_root = fs::canonicalize(outside.path()).unwrap();
        fs::create_dir_all(outside_root.join("jdk/bin")).unwrap();
        fs::create_dir_all(outside_root.join("store/stale")).unwrap();
        fs::write(outside_root.join("jdk/bin/java"), "java").unwrap();
        fs::write(outside_root.join("store/stale/f"), "stale").unwrap();
        symlink("missing.zip", outside_root.join("jdk/bin/src.zip")).unwrap();
        let temp = Temp::new();
        symlink(outside_root.join("jdk/bin"), temp.0.join("bin")).unwrap();
        symlink(outside_root.join("absent"), temp.0.join("gone")).unwrap();
        let run = |includes: &[&str], policy: &LinkPolicy| {
            glob(
                &temp.0,
                "",
                &strings(includes),
                &[],
                true,
                true,
                &none(),
                policy,
            )
        };
        // Main/archive/local trees: host targets stay an explicit error.
        let error = run(&["bin/**"], &LinkPolicy::default()).unwrap_err();
        assert!(error.contains("outside its repository root"), "{error}");
        // Dangling host links are skipped under any policy.
        assert!(run(&["gone"], &LinkPolicy::default()).unwrap().is_empty());
        // Repository-rule-generated trees may read host paths (local_jdk).
        let generated = LinkPolicy {
            host_reads: true,
            ..LinkPolicy::default()
        };
        assert_eq!(run(&["bin/**"], &generated).unwrap(), ["bin/java"]);
        // A materialized root admits the same link without host reads.
        let materialized = LinkPolicy {
            others: std::sync::Arc::new(vec![("jdk+".to_owned(), outside_root.join("jdk"))].into()),
            ..LinkPolicy::default()
        };
        assert_eq!(run(&["bin/*"], &materialized).unwrap(), ["bin/java"]);
        // Never into the repository store, even for generated trees.
        fs::remove_file(temp.0.join("bin")).unwrap();
        symlink(outside_root.join("store/stale"), temp.0.join("bin")).unwrap();
        let blocked = LinkPolicy {
            host_reads: true,
            blocked: vec![outside_root.join("store")],
            ..LinkPolicy::default()
        };
        let error = run(&["bin/*"], &blocked).unwrap_err();
        assert!(error.contains("outside its repository root"), "{error}");
    }

    #[cfg(unix)]
    // Linux only: Linux errno numbers and non-UTF-8 names (APFS refuses them).
    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_file_types_and_non_utf8_names_error() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::net::UnixListener;
        let temp = Temp::new();
        let listener = UnixListener::bind(temp.0.join("socket")).unwrap();
        assert!(
            temp.run(&["socket"], &[], true, true)
                .unwrap_err()
                .contains("file type")
        );
        drop(listener);
        fs::remove_file(temp.0.join("socket")).unwrap();
        fs::write(temp.0.join(std::ffi::OsString::from_vec(vec![0xff])), "").unwrap();
        assert!(
            temp.run(&["*"], &[], true, true)
                .unwrap_err()
                .contains("non-UTF-8")
        );
    }

    #[test]
    fn ignored_directories_are_neither_results_nor_traversed() {
        let temp = Temp::new();
        temp.file("p/BUILD");
        for path in [
            "p/a.js",
            "p/node_modules/dep/index.js",
            "p/src/node_modules/x.js",
            "p/src/keep.js",
            "p/.venv/lib/site.py",
            "p/vendor/lib.js",
            "p/vendored/lib.js",
            // A BUILD file inside an ignored directory is no boundary either.
            "p/gen/BUILD",
            "p/gen/x.js",
        ] {
            temp.file(path);
        }
        // A regular file whose path matches an entry is still a source.
        temp.file("p/files/node_modules");
        let ignored = ignoring(&["p/vendor", "p/gen"], &["**/node_modules", "**/.venv"]);
        let run = |includes: &[&str], dirs: bool, empty: bool, ignored: &IgnoredSubdirectories| {
            glob(
                &temp.0,
                "p",
                &strings(includes),
                &[],
                dirs,
                empty,
                ignored,
                &LinkPolicy::default(),
            )
        };
        assert_eq!(
            run(&["**"], false, false, &ignored).unwrap(),
            [
                "BUILD",
                "a.js",
                "files",
                "files/node_modules",
                "src",
                "src/keep.js",
                "vendored",
                "vendored/lib.js"
            ]
        );
        assert_eq!(
            run(&["**/*.js"], true, false, &ignored).unwrap(),
            ["a.js", "src/keep.js", "vendored/lib.js"]
        );
        // Without ignored entries, the same trees are globbed (gen is a
        // subpackage boundary).
        assert_eq!(
            run(&["**/*.js"], true, false, &none()).unwrap(),
            [
                "a.js",
                "node_modules/dep/index.js",
                "src/keep.js",
                "src/node_modules/x.js",
                "vendor/lib.js",
                "vendored/lib.js"
            ]
        );
        // An include that only reaches ignored directories matches nothing.
        assert!(
            run(&["node_modules/**"], false, false, &ignored)
                .unwrap_err()
                .contains("didn't match anything")
        );
        assert!(run(&["vendor"], false, true, &ignored).unwrap().is_empty());
        // Entries are repository-relative: the package prefix matters.
        assert_eq!(
            run(&["vendor/*.js"], true, false, &ignoring(&["vendor"], &[])).unwrap(),
            ["vendor/lib.js"]
        );
        // Deterministic: sorted and identical across runs.
        assert_eq!(
            run(&["**"], false, false, &ignored).unwrap(),
            run(&["**"], false, false, &ignored).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ignored_host_directory_links_are_skipped_before_the_link_policy() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        let host = Temp::new();
        temp.file("a.txt");
        host.file("x/h.txt");
        // A `bazel-out`-shaped convenience link to a host directory.
        symlink(&host.0, temp.0.join("bazel-out")).unwrap();
        let run = |ignored: &IgnoredSubdirectories| {
            glob(
                &temp.0,
                "",
                &strings(&["**/*.txt"]),
                &[],
                true,
                true,
                ignored,
                &LinkPolicy::default(),
            )
        };
        // Not ignored: the main repository's explicit host-link refusal.
        assert!(
            run(&none())
                .unwrap_err()
                .contains("outside its repository root")
        );
        // Ignored (.bazelignore entry or REPO.bazel ignore_directories):
        // neither traversed nor read, so no refusal.
        assert_eq!(run(&ignoring(&["bazel-out"], &[])).unwrap(), ["a.txt"]);
        assert_eq!(run(&ignoring(&[], &["bazel-*"])).unwrap(), ["a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn ignored_symlinks_to_directories_are_skipped_without_traversal() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        temp.file("real/a.js");
        temp.file("file.js");
        symlink(temp.0.join("real"), temp.0.join("node_modules")).unwrap();
        symlink(temp.0.join("file.js"), temp.0.join("linked.js")).unwrap();
        let ignored = ignoring(&[], &["**/node_modules", "linked.js"]);
        let run = |ignored: &IgnoredSubdirectories| {
            glob(
                &temp.0,
                "",
                &strings(&["**/*.js"]),
                &[],
                true,
                true,
                ignored,
                &LinkPolicy::default(),
            )
        };
        // Ignored symlink to a directory: skipped like the directory itself.
        // A symlink to a file is no directory, so ignoring cannot skip it.
        assert_eq!(
            run(&ignored).unwrap(),
            ["file.js", "linked.js", "real/a.js"]
        );
        assert_eq!(
            run(&none()).unwrap(),
            ["file.js", "linked.js", "node_modules/a.js", "real/a.js"]
        );
    }
}
