//! Native action execution for an initial Bazel subset, not full Bazel.
//!
//! A fresh working directory is isolation for build state, NOT a security
//! sandbox. Arbitrary shell commands can access the host, network, clock, and
//! absolute paths; they are not hermetic. Sources and the cache must not be
//! modified by an adversary racing filesystem checks. Symlink checks prevent
//! accidental escapes, but are not a substitute for OS sandboxing.
//!
//! A process gets exactly its action environment (docs/ACTION_ENV.md): the
//! fixed variables, then the values the client environment has for its
//! inherited names (resolved when the action is planned, crate::action_env),
//! then TMPDIR. Nothing else from the caller's environment is inherited:
//! otherwise secrets could leak and an unkeyed environment variable could
//! silently change a cached result; the resolved inherited values are keyed.
//! The executed environment is [`resolved_environment`] (with TMPDIR replaced
//! last), the same map the remote cache key's `Command.environment_variables`
//! is built from (N41, docs/REMOTE_CACHE.md), so a remote entry describes
//! exactly the environment the action ran with.
//! TMPDIR is the client's TMPDIR, or `/tmp` when it is unset or empty, under
//! every strategy, replacing any TMPDIR of the action environment
//! (PosixLocalEnvProvider.rewriteLocalEnv,
//! exec/local/PosixLocalEnvProvider.java:41-59; [`local_tmpdir`]); like
//! Bazel's, it is shared between actions and not keyed. The working
//! directory's spelling is intentionally not stable, so actions must not
//! embed it in output.
//!
//! Tree artifacts (declared directories, docs/ACTIONS_PARAMS.md) are directory
//! outputs and inputs: their regular files and subdirectories are keyed,
//! staged and published. A symlink inside a tree output is followed to the
//! file or directory it resolves to, like Bazel's TreeArtifactValue.visitTree
//! (docs/TREE_SYMLINKS.md): the tree holds what it resolved to at its own
//! path, and publication materializes it (a published tree has no symlinks).
//! Source directories (source artifacts naming a directory,
//! docs/SOURCE_DIRECTORIES.md) are directory inputs keyed by content like
//! Bazel's tracked source directories: symlinks below them are followed,
//! dangling ones kept, and each is read once per process.
//!
//! Staging and publication never copy file contents (docs/HARDLINK_STAGING.md).
//! Every staged or published regular file is an inode of the cache's
//! content-addressed store `cas/<sha256>-<mode>`, whose blobs are read-only
//! (0444 plus the keyed executable bits). Inputs are hardlinked from the
//! store into the execution root, like Bazel's hermetic linux-sandbox
//! (sandbox/HardlinkedSandboxedSpawn.java:80-102, a copy when a hardlink
//! fails); one content (and executable bits) is one inode, so a file reachable
//! at two input paths has one identity. Bytes from outside the cache are
//! copied into the store once. Output files are linked into the store from
//! the execution root (Bazel moves outputs by rename,
//! sandbox/SandboxHelpers.java:178-236). A process that modifies a staged
//! input in place fails like LinuxSandboxedSpawnRunner
//! .checkForConcurrentModifications (:478-521) and the damaged blob is
//! discarded. `actions.symlink` outputs are real symlinks to the target's
//! input path (analysis/actions/SymlinkAction.java:218-238).
//!
//! Per-process memos keep the execution phase from inspecting the same
//! cache-owned state once per action, like Bazel's per-build metadata:
//! - a published tree artifact (`<root>/actions/<key>/outputs/...`, read-only
//!   by contract and checked by `tree_valid`) is read once and shared as an
//!   `Arc<Tree>` by every consumer, like Bazel's in-memory TreeArtifactValue;
//!   its producer seeds the entry (cache check or publication) and replaces
//!   or drops it whenever it publishes the tree again (`read_staged`);
//! - a file of the cache's immutable stores (the content-addressed
//!   repository tree stores, `REPOSITORY_TREE_STORES`, and blobs) is read
//!   once (`file_memo`);
//! - cache-owned directories in `actions/`, `cas/` and the repository tree
//!   stores (never the execution roots under `work/`, nor the working areas
//!   of repository rules and module extensions) are lstat'ed once to
//!   establish that they are real directories (`no_linked_ancestor`);
//! - a file's digest is remembered only for a state this process observed
//!   (`DigestMemo`): a settled state (timestamps at least 2 s older than
//!   the read, crate::digest_memo::RACY_MARGIN) for every path of its
//!   inode, a racy one only at the path where this process established the
//!   content — a store blob it validated or created, an output it
//!   published — until it removes or replaces that path. A stat key alone
//!   never vouches for a racy file: a file deleted and replaced by one of
//!   the same size inside one timestamp tick passes its inode number and
//!   timestamps on.
//!
//! Only bazel-rs writes these areas, so an edit made there while a command
//! runs, after its first look, is not seen again by that command (the next
//! one starts with empty per-process memos, re-verifies the repository trees
//! it materializes and takes repository tree files from the persistent
//! digest memo only by their change time); staging still checks the digest
//! of every blob it links, and of a repository tree file it links an
//! executable to (`stage_tree_link`) (docs/HARDLINK_STAGING.md, "Per-process
//! memos"; across commands: docs/DIGEST_MEMO.md, "Trust").
//! Workspace files and every other path outside the cache keep the full
//! checks on every use. Many inputs (or tree files) are read and hashed on
//! several threads (`try_map_ordered`, helpers from one process-wide budget
//! of as many threads as cores), reporting the error a sequential read
//! reports.

use crate::fast_hash::{FxHashMap, FxHashSet};
use crate::shared_path::SharedPath;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

// `native-action-v8` (integration of N41 with N42, docs/ACTION_ENV.md and
// docs/REMOTE_CACHE.md): Bazel's spawn argv (genrules source
// genrule-setup.sh, which is a keyed input; run_shell's `$0` padding and a
// File executable's argv[0] are framed) and the N42 action environment
// (the fixed map, the inherited names and their resolved client values,
// ActionEnvironment.addTo plus ActionCacheChecker.computeEffectiveEnvironment);
// output roots are k8-* (D1 closed). N23d features (tree artifacts, parameter
// files, execution requirements, transforms) are framed in an extra block.
// Hardlink staging (N36) changes no key. Manifests (symlink outputs since
// N36) moved to v8 with the key, so v7 entries rebuilt once.
// `native-action-v10` (snapshot-keys, SURVEY3 S1): the action's id (its
// owner) is no longer keyed, its mnemonic is (as in SpawnAction.computeKey);
// every key changed, so v8 entries rebuild once (the manifests stay v9).
const FORMAT: &str = "native-action-v10";
/// The format of the published entries' manifests: `native-action-v9`
/// (fix-digest-memo; the key was `native-action-v8` then, FORMAT). Binaries
/// that wrote v8 manifests could publish another action's output — their
/// per-process digest memo answered for a new file with the digest of a
/// deleted one (docs/DIGEST_MEMO.md, "Upgrade note") — and such an entry is
/// self-consistent (its manifest names the bytes it holds), so no check of
/// it could tell. An entry of any other format is a cache miss, never an
/// error: the action runs once more and its entry is replaced.
const MANIFEST_FORMAT: &str = "native-action-v9";

/// The manifest format of an entry this process published without
/// persisting it (a sibling name rebound while its spawn ran,
/// sibling_names): valid only for this process — later commands and other
/// binaries see another format and execute the action again.
fn transient_manifest_format() -> &'static str {
    static FORMAT: OnceLock<String> = OnceLock::new();
    FORMAT.get_or_init(|| {
        let started = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!(
            "{MANIFEST_FORMAT} transient {}-{started}",
            std::process::id()
        )
    })
}
/// The content-addressed store below the cache root.
const CAS: &str = "cas";
/// Read and copy buffer for streamed digests.
const BUFFER_BYTES: usize = 1 << 20;
// Caps of the per-process memos. A memo starts over when it would exceed
// its cap, which is always safe: a memo only saves work, and consumers keep
// what they took from it (shared trees are Arcs, inputs are copies). Their
// worst-case footprints at the caps (32-byte digests, absolute paths of
// 160-230 bytes as on ~/code, hash-table and B-tree slack included): digest
// memo ~45 MB of settled states plus ~85 MB of produced files, tree memo
// ~440 MB (1 Mi entries), file memo ~85 MB, output memo ~110 MB,
// directory memos ~60 MB each. The warm `oauth2token/...` build (689
// actions) fills about 3% of them: 8.9k digests, 958 tree entries, 7.4k
// store files, 7.3k directories; the warm `//src/ts/...` build (24,608
// actions) holds ~430k tree entries and ~19k published outputs.
/// Settled file states with a known digest (88 bytes each, no allocation),
/// and files the process produced (a path and 88 bytes each).
const DIGEST_MEMO_LIMIT: usize = 1 << 18;
/// Entries (files plus directories) of memoized published trees. A
/// TypeScript build's `node_modules` package trees hold ~430k (~/code
/// `//src/ts/...`): a smaller memo starts over during a warm build and its
/// consumers walk the trees again.
const TREE_MEMO_LIMIT: usize = 1 << 20;
/// Remembered cache-owned real directories (one path each).
const DIRECTORY_MEMO_LIMIT: usize = 1 << 18;
/// Remembered immutable-store files (a path and 48 bytes each).
const FILE_MEMO_LIMIT: usize = 1 << 18;
/// Remembered published outputs (a path, and an input or a link text).
const OUTPUT_MEMO_LIMIT: usize = 1 << 18;
/// Published symlink outputs followed when they are inputs (a chain).
const MAX_LINK_DEPTH: usize = 32;
// Bazel 9.3 OutputPermissions.READONLY: all completed regular action outputs,
// including non-executable writes, normalize after execution, not during it.
const OUTPUT_MODE: u32 = 0o555;
// Completed tree artifacts: every entry below the root (files and
// subdirectories) is chmod'ed by
// ActionOutputMetadataStore.constructTreeArtifactValueFromFilesystem
// (skyframe/ActionOutputMetadataStore.java:245-281); genuine Bazel 9.3 also
// leaves the root read-only (0555, observed by the paired capture,
// tests/fixtures/actions_params/reference_receipt.json).
const TREE_ROOT_MODE: u32 = 0o555;
const SHELL: &str = "/bin/bash";
const SHELL_FLAGS: [&str; 4] = ["-e", "-o", "pipefail", "-c"];
const LOG_TAIL_BYTES: usize = 64 * 1024;
const SPAWN_RETRY_DELAYS_MS: [u64; 7] = [1, 2, 4, 8, 16, 32, 64];
static NEXT_WORK: AtomicU64 = AtomicU64::new(0);

/// An action's source inputs (path, destination): one list shared by the
/// planned actions with the same entries (mem4: OpenROAD's 655 GenerateMoc
/// actions list 39 distinct lists of ~5,800 headers, its 13,000 runfiles
/// manifests and trees 4,600). Reads go through `Deref` to the `Vec`; a
/// change copies a shared list first (`Arc::make_mut`), so sharing is never
/// observable. Compares, hashes, prints (`Debug`) and encodes as the `Vec`.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct InputPairs(Arc<Vec<(SharedPath, SharedPath)>>);

impl InputPairs {
    /// The entries, moved out when this is their only holder.
    pub fn into_vec(self) -> Vec<(SharedPath, SharedPath)> {
        Arc::try_unwrap(self.0).unwrap_or_else(|shared| (*shared).clone())
    }

    /// Whether both hold one shared list.
    pub fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The address of the list (diagnostics: shared lists measured once).
    pub fn as_ptr(&self) -> *const () {
        Arc::as_ptr(&self.0).cast()
    }

    /// This list, or the one with byte-identical entries that another
    /// planned action holds (planning calls it once per planned action).
    /// Lists below [`SHARED_INPUTS_MIN`] entries are kept as they are. The
    /// table holds weak references: a list is shared while one of its
    /// holders lives.
    pub fn shared(self) -> Self {
        use std::hash::Hasher as _;
        if self.0.len() < SHARED_INPUTS_MIN {
            return self;
        }
        let mut hasher = crate::fast_hash::FxHasher::default();
        hasher.write_usize(self.0.len());
        for (path, destination) in self.0.iter() {
            hasher.write(path.as_os_str().as_encoded_bytes());
            hasher.write_u8(0xff);
            hasher.write(destination.as_os_str().as_encoded_bytes());
            hasher.write_u8(0xfe);
        }
        let hash = hasher.finish();
        let shard = &SHARED_INPUTS[crate::fast_hash::shard_of(hash, SHARED_INPUTS_SHARDS)];
        let mut table = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let known = table.entry(hash).or_default();
        known.retain(|list| list.strong_count() > 0);
        let same = |a: &(SharedPath, SharedPath), b: &(SharedPath, SharedPath)| {
            a.0.as_os_str() == b.0.as_os_str() && a.1.as_os_str() == b.1.as_os_str()
        };
        for list in known.iter() {
            if let Some(list) = list.upgrade()
                && list.len() == self.0.len()
                && list.iter().zip(self.0.iter()).all(|(a, b)| same(a, b))
            {
                return Self(list);
            }
        }
        known.push(Arc::downgrade(&self.0));
        self
    }
}

/// Lists shorter than this are not looked up for sharing
/// ([`InputPairs::shared`]).
const SHARED_INPUTS_MIN: usize = 8;
const SHARED_INPUTS_SHARDS: usize = 16;

type SharedInputsTable = HashMap<
    u64,
    Vec<std::sync::Weak<Vec<(SharedPath, SharedPath)>>>,
    crate::fast_hash::FxBuildHasher,
>;

/// [`InputPairs::shared`]'s lists by a hash of their entries' bytes.
static SHARED_INPUTS: std::sync::LazyLock<Vec<Mutex<SharedInputsTable>>> =
    std::sync::LazyLock::new(|| {
        (0..SHARED_INPUTS_SHARDS)
            .map(|_| Mutex::default())
            .collect()
    });

impl std::ops::Deref for InputPairs {
    type Target = Vec<(SharedPath, SharedPath)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for InputPairs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

impl From<Vec<(SharedPath, SharedPath)>> for InputPairs {
    fn from(inputs: Vec<(SharedPath, SharedPath)>) -> Self {
        Self(Arc::new(inputs))
    }
}

impl FromIterator<(SharedPath, SharedPath)> for InputPairs {
    fn from_iter<I: IntoIterator<Item = (SharedPath, SharedPath)>>(iter: I) -> Self {
        Self(Arc::new(iter.into_iter().collect()))
    }
}

impl<'a> IntoIterator for &'a InputPairs {
    type Item = &'a (SharedPath, SharedPath);
    type IntoIter = std::slice::Iter<'a, (SharedPath, SharedPath)>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl std::fmt::Debug for InputPairs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

/// Encoded raw (paths as bytes) in a planned request (crate::snapshot::codec).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Action {
    pub id: String,
    pub command: String,
    /// Source inputs (path, destination), shared with the artifacts they
    /// list (crate::shared_path).
    #[serde(with = "crate::snapshot::codec::input_pairs")]
    pub inputs: InputPairs,
    #[serde(with = "crate::snapshot::codec::paths")]
    pub outputs: Vec<PathBuf>,
    /// Native write, mutually exclusive with `program` and shell commands.
    pub write: Option<WriteAction>,
    /// Direct executable; `None` selects Bash unless this is a native write.
    pub program: Option<String>,
    /// Literal process arguments, or shell positional parameters starting at
    /// `$1`; interned (crate::interner: a package's compiles repeat the same
    /// flags thousands of times).
    pub arguments: Vec<crate::interner::IStr>,
    /// The fixed part of the action environment (a TMPDIR entry is keyed
    /// but replaced by the local TMPDIR, [`local_tmpdir`]).
    pub environment: BTreeMap<String, String>,
    /// Enable errexit and pipefail flags; ignored for writes/direct runs.
    /// Genrules get these from Bazel's genrule-setup.sh instead (N41).
    pub shell_strict: bool,
    /// Starlark-action features (docs/ACTIONS_PARAMS.md).
    pub extra: ActionExtra,
    /// Pass an empty `$0` before the shell's positional arguments
    /// (StarlarkActionFactory.java:627-631: run_shell with `arguments`).
    pub shell_pad: bool,
    /// `program` is a File's execution path: it runs from the execution
    /// root with that path as argv[0], as Bazel's spawn does.
    pub executable_file: bool,
    /// The rule tags that are execution requirements
    /// (TargetUtils.getExecutionInfo); with the keys of
    /// `extra.execution_info` they decide remote cacheability
    /// (actions/Spawns.java:29-56). Not part of the native key.
    pub execution_info: BTreeSet<String>,
    /// Compiled-in inputs (execution path, bytes), stored as executable
    /// content-addressed blobs and staged like every input
    /// (crate::builtin_tools::GENRULE_SETUP); encoded as the blob's tag.
    #[serde(with = "crate::snapshot::codec::embedded")]
    pub embedded_inputs: Vec<(PathBuf, &'static [u8])>,
    /// Why this spawn's remote cache key cannot equal Bazel's (an execution
    /// platform whose properties analysis did not resolve); such spawns
    /// never use the remote cache or remote execution.
    pub remote_unsupported: Option<String>,
    /// The spawn's exec properties and execution platform, for its REAPI
    /// `Platform` (PlatformUtils.getPlatformProto,
    /// crate::remote_execution::platform_properties). Not part of the
    /// native key.
    pub remote_platform: crate::remote_execution::SpawnPlatform,
    /// Invocation-local interrupt of the execution graph (crate::interrupt):
    /// without `--keep_going` the first failure stops this action's spawns;
    /// a Java compilation also stops between its attempts. Never keyed or
    /// persisted; the scheduler installs its failure interrupt.
    #[serde(skip)]
    pub execution_cancel: Option<Arc<crate::interrupt::Interrupt>>,
}

/// The process argv, exactly as Bazel's spawn has it
/// (BashCommandConstructor.asExecArgv, SpawnAction.Builder.setShellCommand):
/// the remote cache key's `Command.arguments` and the executed argv.
pub fn arguments(action: &Action) -> Vec<String> {
    let mut argv = executable_part(action, action.program.as_ref());
    argv.extend(action.arguments.iter().map(|argument| argument.to_string()));
    argv
}

/// The argv before the arguments: the program, or the shell, its flags,
/// the command and the empty `$0`.
fn executable_part(action: &Action, program: Option<&String>) -> Vec<String> {
    let mut argv = Vec::new();
    match program {
        Some(program) => argv.push(program.clone()),
        None => {
            argv.push(SHELL.to_owned());
            if action.shell_strict {
                argv.extend(SHELL_FLAGS.iter().map(|flag| (*flag).to_owned()));
            } else {
                argv.push("-c".to_owned());
            }
            argv.push(action.command.clone());
            if action.shell_pad {
                argv.push(String::new());
            }
        }
    }
    argv
}

/// `--subcommands` (ExecutionOptions.showSubcommands, ShowSubcommands
/// FALSE/TRUE/PRETTY_PRINT): 0, 1 or 2.
static SUBCOMMANDS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `--subcommands` / `-s` (BoolOrEnumConverter of ShowSubcommands,
/// ExecutionOptions.java:642-647): `Some(Ok(mode))` when `arg` is one
/// (0 false, 1 true, 2 pretty_print).
pub fn parse_subcommands(arg: &str) -> Option<Result<u8, String>> {
    match arg {
        "-s" => return Some(Ok(1)),
        "-s-" => return Some(Ok(0)),
        _ => {}
    }
    let rest = arg.strip_prefix("--")?;
    if let Some(value) = rest.strip_prefix("subcommands=") {
        return Some(match value.to_ascii_lowercase().as_str() {
            "pretty_print" => Ok(2),
            "true" | "1" | "yes" | "t" | "y" => Ok(1),
            "false" | "0" | "no" | "f" | "n" => Ok(0),
            _ => Err(format!(
                "While parsing option {arg}: Not a valid subcommand option: '{value}' (should be true, pretty_print or false)"
            )),
        });
    }
    crate::configuration::boolean_option(arg, "subcommands").map(|value| value.map(u8::from))
}

/// Install this command's `--subcommands` mode.
pub fn set_subcommands(mode: u8) {
    SUBCOMMANDS.store(mode, Ordering::Relaxed);
}

/// `--check_up_to_date` (ExecutionOptions.checkUpToDate, :200-211):
/// CheckUpToDateFilter prohibits executing any action the action cache
/// does not hold (exec/CheckUpToDateFilter.java).
static CHECK_UP_TO_DATE: AtomicBool = AtomicBool::new(false);

/// Set `--check_up_to_date` for this command.
pub fn set_check_up_to_date(value: bool) {
    CHECK_UP_TO_DATE.store(value, Ordering::Relaxed);
}

/// Whether `--check_up_to_date` is set for this command.
pub fn check_up_to_date() -> bool {
    CHECK_UP_TO_DATE.load(Ordering::Relaxed)
}

/// ActionExecutionContext.maybeReportSubcommand (:459-499): a SUBCOMMAND
/// event before a spawn reaches its runner (crate::action_console);
/// `execroot` is the spawn's own execution root.
fn report_subcommand(action: &Action, execroot: &Path, runner: &str) {
    let mode = SUBCOMMANDS.load(Ordering::Relaxed);
    if mode == 0 {
        return;
    }
    crate::note!(
        "SUBCOMMAND: {}",
        crate::action_console::subcommand(action, execroot, runner, mode == 2)
    );
}

/// Spawns.mayBeCachedRemotely and mayBeExecutedRemotely
/// (actions/Spawns.java:34-56) over the rule tags and the action's
/// execution requirements.
/// `Spawns.mayBeCached`: no `no-cache` and no `local` (the disk cache's
/// policy; [`remote_policy`]'s first value adds `no-remote` and
/// `no-remote-cache`).
pub fn may_be_cached(action: &Action) -> bool {
    let has = |key: &str| {
        action.execution_info.contains(key) || action.extra.execution_info.contains_key(key)
    };
    !has("no-cache") && !has("local")
}

/// The write policy of a locally executed spawn's results: the spawn
/// cache's, or after a remote execution's `--remote_local_fallback`
/// (RemoteSpawnRunner.execLocallyAndUpload) the remote cache's under
/// `--remote_upload_local_results`.
fn remote_write(
    remote_exec: bool,
    fallback: bool,
    write: crate::remote_cache::CachePolicy,
) -> crate::remote_cache::CachePolicy {
    if remote_exec && fallback {
        crate::remote_cache::CachePolicy {
            remote: crate::remote_cache::active().is_some_and(|remote| remote.upload_local_results),
            disk: false,
        }
    } else {
        write
    }
}

pub fn remote_policy(action: &Action) -> (bool, bool) {
    let has = |key: &str| {
        action.execution_info.contains(key) || action.extra.execution_info.contains_key(key)
    };
    let cached = !has("no-cache") && !has("local") && !has("no-remote") && !has("no-remote-cache");
    let executed = !has("local") && !has("no-remote") && !has("no-remote-exec");
    (cached, executed)
}

/// The environment a process action runs with, before TMPDIR: the fixed
/// values, then the resolved client values of the inherited names, which
/// override fixed ones (ActionEnvironment.resolve, ActionEnvironment.java:
/// 113-122). A declared TMPDIR stays in this map (Bazel keys it in
/// `Command.environment_variables`); the executor replaces it last with the
/// local TMPDIR (PosixLocalEnvProvider.rewriteLocalEnv, [`local_tmpdir`]). The
/// remote cache Command is built from this same map.
pub fn resolved_environment(action: &Action) -> BTreeMap<String, std::ffi::OsString> {
    let mut environment: BTreeMap<String, std::ffi::OsString> = action
        .environment
        .iter()
        .map(|(name, value)| (name.clone(), value.into()))
        .collect();
    for (name, value) in &action.extra.client_environment {
        environment.insert(name.clone(), value.clone());
    }
    environment
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ActionExtra {
    /// Outputs (members of `Action::outputs`) that are tree artifacts.
    #[serde(with = "crate::snapshot::codec::path_set")]
    pub tree_outputs: BTreeSet<PathBuf>,
    /// Outputs (members of `Action::outputs`) that are unresolved symlink
    /// artifacts (ctx.actions.declare_symlink): the action leaves a symlink
    /// there whose literal link text is the artifact's value, like Bazel's
    /// UnresolvedSymlinkArtifactValue (docs/UNRESOLVED_SYMLINKS.md).
    #[serde(with = "crate::snapshot::codec::path_set")]
    pub symlink_outputs: BTreeSet<PathBuf>,
    /// Input destinations that are unresolved symlink artifacts: read with
    /// readlink (never followed), keyed by their link text and staged as
    /// symlinks with that text (SandboxHelpers.processInputFiles,
    /// SymlinkTreeHelper.createRunfilesSymlinks).
    #[serde(with = "crate::snapshot::codec::path_set")]
    pub symlink_inputs: BTreeSet<PathBuf>,
    /// Input destinations that are tree artifacts (directories); every other
    /// input must be a regular file or a source directory.
    #[serde(with = "crate::snapshot::codec::path_set")]
    pub tree_inputs: BTreeSet<PathBuf>,
    /// Input destinations that are source directories: source artifacts
    /// naming a directory (a package's directory used as a file target, an
    /// external repository's directory such as rules_js's npm `package`),
    /// keyed by everything below them like Bazel 9.3's tracked source
    /// directories (ArtifactFunction.createSourceValue,
    /// TrackSourceDirectoriesFlag) and staged as a real directory of their
    /// files ([`SourceDirectory`], docs/SOURCE_DIRECTORIES.md).
    #[serde(with = "crate::snapshot::codec::path_set")]
    pub source_directories: BTreeSet<PathBuf>,
    /// Parameter files (CommandLines.ParamFileActionInput): written below
    /// the execution root before the process starts; content-keyed.
    #[serde(with = "crate::snapshot::codec::path_contents")]
    pub param_files: Vec<(PathBuf, Vec<u8>)>,
    /// The inherited part of the action environment: names whose values
    /// come from the client environment (ActionEnvironment.getInheritedEnv).
    pub inherited_environment: BTreeSet<String>,
    /// The client values of the inherited names that the client
    /// environment sets, resolved for each run by the planned request's
    /// finalize (crate::request; ActionEnvironment::resolve_inherited);
    /// keyed, and they override fixed values of the same name. Never
    /// encoded: a snapshot holds no environment values.
    #[serde(skip)]
    pub client_environment: BTreeMap<String, std::ffi::OsString>,
    /// Execution requirements: keyed, no local effect.
    pub execution_info: BTreeMap<String, String>,
    /// The spawn mnemonic (Spawn.getMnemonic): "Genrule" for genrule actions
    /// (GenRuleAction.java:35), "TestRunner" for test spawns
    /// (TestRunnerAction.java:112), the Starlark `mnemonic` parameter or
    /// "Action" for ctx.actions spawns (StarlarkActionFactory.java:811).
    /// Keyed like SpawnAction.computeKey's `fp.addString(mnemonic)` (in
    /// place of the action's id since `native-action-v10`); --strategy
    /// matches it (SpawnStrategyRegistry.getStrategies:142-143), and that
    /// strategy selection never changes an action cache key.
    pub mnemonic: String,
    /// A native, process-free transform of one input into the only output.
    pub transform: Option<Transform>,
    /// Input destinations whose digests are excluded from the action key:
    /// constant-metadata artifacts (Artifact.isConstantMetadata), the
    /// volatile workspace status file and the volatile build-info files a
    /// transform_version_file action writes (BazelWorkspaceStatusAction
    /// marks them "constant metadata", BazelWorkspaceStatusAction.java
    /// :211-215; BuildInfoFileWriteAction's volatile output is created with
    /// getConstantMetadataArtifact, StarlarkActionFactory.java:514-519).
    /// Their bytes are staged like any input's, but a change does not
    /// rebuild the consumer (ActionKeyComputer skips constant metadata).
    #[serde(with = "crate::snapshot::codec::paths")]
    pub constant_metadata: Vec<PathBuf>,
    /// JavaBuilder's semantic intent, distinct from either staged attempt.
    pub java_compile: Option<Box<crate::java_compile::JavaCompileSpec>>,
    /// The registration's aquery description (crate::aquery::Meta),
    /// recorded only while the aquery command captures: never keyed,
    /// executed or persisted.
    #[serde(skip)]
    pub aquery: Option<std::sync::Arc<crate::aquery::Meta>>,
    /// The tools' runfiles directories among the inputs (the shared input
    /// groups that are runfiles trees, crate::scheduler::InputGroup), set
    /// when the scheduler lists them for an execution: a standalone spawn
    /// in the persistent execution root gets each as a real directory of
    /// links (crate::action::local_execroot). Never keyed or persisted.
    #[serde(skip)]
    pub runfiles_roots: Box<[PathBuf]>,
    /// The owner as the console reports it (ActionOwner: label, location,
    /// target kind, aspects, tool configuration; crate::action_console),
    /// one shared value per configured target, set by planning. Never
    /// keyed.
    #[serde(with = "crate::snapshot::codec::optional_shared_path")]
    pub owner: Option<SharedPath>,
    /// The raw progress message when it is not the mnemonic's default
    /// (`progress_message`, a genrule's `message`, a C++ compile's source;
    /// `%{label}`/`%{output}` placeholders resolved when printed,
    /// crate::action_console::describe). Never keyed.
    #[serde(with = "crate::snapshot::codec::optional_shared_path")]
    pub progress: Option<SharedPath>,
    /// The path-mapped command line of a spawn registered in a
    /// `--experimental_output_paths=strip` configuration
    /// (crate::path_mapping, docs/PATH_MAPPING.md); whether the spawn runs
    /// with it is decided by [`path_mapping_effective`] and, at execution,
    /// by its inputs' collisions.
    pub path_mapping: Option<Box<PathMapping>>,
    /// The `--modify_execution_info` values of the action's configuration
    /// when a Starlark transition set them (NativeOptions
    /// ::modify_execution_info): the planned request's finalize applies
    /// them instead of the command line's (crate::execution_options).
    pub execution_info_modifiers: Option<Arc<[String]>>,
}

/// The path-mapped command line of a spawn (CommandLines.expand with a
/// StrippingPathMapper): what [`Action::program`], [`Action::arguments`]
/// and the command line's parameter files are under path mapping.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PathMapping {
    /// The mapped program (SingletonCommandLine of the executable path:
    /// `None` when it is the action's own).
    pub program: Option<String>,
    /// The mapped arguments (`None`: the action's own).
    pub arguments: Option<Vec<crate::interner::IStr>>,
    /// The command line's parameter files at their mapped paths with their
    /// mapped contents; they replace the first [`Self::replaces`] entries
    /// of [`ActionExtra::param_files`] (the unmapped command line's
    /// parameter files), whose other entries (a tool's empty runfiles) are
    /// staged at their mapped paths.
    #[serde(with = "crate::snapshot::codec::path_contents")]
    pub param_files: Vec<(PathBuf, Vec<u8>)>,
    pub replaces: usize,
    /// The error expanding the mapped command line (a map_each failing
    /// under the mapping): a mapped spawn fails with it.
    pub error: Option<String>,
    /// A ParameterFileWriteAction whose effective output paths mode is
    /// STRIP and whose inputs do not collide: the mapped bytes it writes
    /// (its [`WriteAction::content`] stays the unmapped command line,
    /// which `Target.actions` shows).
    pub write_content: Option<Vec<u8>>,
    /// Action.getAdditionalArtifactsForPathMapping (a direct-classpath
    /// Turbine's full classpath, JavaHeaderCompileAction): artifacts that
    /// are no inputs but take part in the collision check
    /// (StrippingPathMapper.isPathStrippable) and the `.jdeps` unmapping.
    pub additional_artifacts: Vec<String>,
    /// The `.jdeps` output a mapped spawn's action rewrites from mapped to
    /// unmapped paths before publishing it (JavaHeaderCompileAction
    /// .afterExecute; crate::java_deps::rewrite). A Java compilation
    /// decides by its classpath mode (crate::action::java).
    pub rewrite_jdeps: Option<String>,
    /// A Java compilation's mapped flags (its JavaCompileSpec::flags under
    /// the StrippingPathMapper; crate::action::java maps its classpath).
    pub java_flags: Option<Vec<String>>,
}

impl PathMapping {
    /// The mapping of an expanded command line: `arguments` and `replaces`
    /// parameter files unmapped, `mapped` the mapped expansion.
    pub(crate) fn of_expansion(
        program: Option<String>,
        arguments: &[String],
        replaces: usize,
        mapped: Result<crate::command_line::Expanded, String>,
    ) -> Self {
        match mapped {
            Ok((mapped, param_files)) => Self {
                program,
                arguments: (mapped != arguments).then(|| crate::interner::IStr::all(mapped)),
                param_files,
                replaces,
                ..Self::default()
            },
            Err(error) => Self {
                program,
                replaces,
                error: Some(error),
                ..Self::default()
            },
        }
    }
}

/// PathMappers.getEffectiveOutputPathsMode of a spawn: registered in a
/// `strip` configuration and opted in by its final execution requirements
/// (the rule tags and the requirements, `--modify_execution_info`
/// applied) or its mnemonic. Its inputs may still collide at execution
/// ([`prepare`]).
pub fn path_mapping_effective(action: &Action) -> bool {
    action.extra.path_mapping.is_some()
        && crate::path_mapping::effective(&action.extra.mnemonic, |key| {
            action.execution_info.contains(key) || action.extra.execution_info.contains_key(key)
        })
}

/// The argv of the path-mapped spawn ([`arguments`] with the mapped
/// program and arguments).
pub fn mapped_arguments(action: &Action) -> Vec<String> {
    let Some(mapping) = &action.extra.path_mapping else {
        return arguments(action);
    };
    let program = mapping.program.as_ref().or(action.program.as_ref());
    let mut argv = executable_part(action, program);
    match &mapping.arguments {
        Some(mapped) => argv.extend(mapped.iter().map(|argument| argument.to_string())),
        None => argv.extend(action.arguments.iter().map(|argument| argument.to_string())),
    }
    argv
}

/// A runfiles mapping: each runfiles path with its input's execution path
/// (`None` for an empty file). One executable's manifest and tree actions
/// share one list, and its paths with the planner's runfiles entries
/// (MEM4).
pub type RunfilesEntries = std::sync::Arc<[(std::sync::Arc<str>, Option<SharedPath>)]>;

/// SymlinkTargetType (vfs/SymlinkTargetType.java): the `target_type` of an
/// unresolved symlink, part of UnresolvedSymlinkAction's key by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SymlinkTargetType {
    Unspecified,
    File,
    Directory,
}

impl SymlinkTargetType {
    /// The enum constant's `name()`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unspecified => "UNSPECIFIED",
            Self::File => "FILE",
            Self::Directory => "DIRECTORY",
        }
    }
}

/// The link text UnresolvedSymlinkAction creates for `target`: Bazel's
/// `PathFragment.create(target)` (UnresolvedSymlinkAction
/// .getTargetPathFragment, analysis/starlark/UnresolvedSymlinkAction.java;
/// vfs/UnixOsPathPolicy.normalize): repeated and trailing separators and
/// `.` segments dropped, `x/..` pairs removed, leading `..` segments of a
/// relative path kept and those of an absolute path dropped.
pub fn unresolved_link_text(target: &str) -> String {
    if target.is_empty() {
        return String::new();
    }
    let absolute = target.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in target.split('/').filter(|segment| !segment.is_empty()) {
        match segment {
            "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            ".." if absolute => {}
            _ => segments.push(segment),
        }
    }
    let joined = segments.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// The digest of an unresolved symlink artifact's value, Bazel's
/// UnresolvedSymlinkArtifactValue (actions/FileArtifactValue.java:1145-1168):
/// the SHA-256 of the link text (ISO-8859-1, i.e. its bytes) with the first
/// byte inverted, so that it never equals a file holding that text.
fn unresolved_symlink_digest(text: &[u8]) -> Sha256Digest {
    let mut digest = digest(text);
    digest.0[0] ^= 0xff;
    digest
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Transform {
    /// SymlinkAction: the output is a real symlink to the target's absolute
    /// input path, so it observes the target's bytes, permission bits and
    /// identity (SymlinkAction.java:218-238).
    Symlink {
        #[serde(with = "crate::snapshot::codec::path")]
        target: PathBuf,
        require_executable: bool,
        /// The expanded progress message that prefixes execution failures
        /// (`<progress message> failed: ...`); not keyed, like Bazel.
        progress: String,
    },
    /// TemplateExpansionAction: literal, sequential replacement of internal
    /// bytes (LocalTemplateExpansionStrategy.getExpandedTemplateUnsafe).
    Template {
        #[serde(with = "crate::snapshot::codec::path")]
        template: PathBuf,
        #[serde(with = "crate::snapshot::codec::byte_pairs")]
        substitutions: Vec<(Vec<u8>, Vec<u8>)>,
        executable: bool,
    },
    /// An actions.transform_version_file/actions.transform_info_file
    /// registration (N63): a placeholder replaced during planning by a
    /// Template expansion of the evaluated translation callback
    /// (BuildInfoFileWriteAction.execute :121-176), or by Unsupported when
    /// the workspace status could not be determined.
    BuildInfo { volatile: bool },
    /// A resolved BuildInfoFileWriteAction (N63 follow-up): the template
    /// expansion whose key is Bazel's computeKey (:189-197) — GUID,
    /// isVolatile and the callback's bzl digest — plus the template input's
    /// digest (an ordinary keyed input), plus `keyed_substitutions`: the
    /// non-timestamp part of the callback result (the volatile callback's
    /// SCM revision/status; the stable callback's whole result, which the
    /// stable variant's regular keyed status input already keys, so it is
    /// equivalent there). The timestamp-bearing substitutions are never
    /// keyed. The volatile status input is constant metadata and the
    /// volatile status action re-executes every build, so a volatile
    /// change — a new timestamp, or a changed SCM key — produces fresh
    /// substitutions under a fresh (or, when nothing but the timestamp
    /// changed, the same) key and volatile_file.h is rewritten with the
    /// current values, like genuine (whose volatile translate likewise
    /// re-runs on timestamp or SCM change and cache-hits when neither
    /// changed, verified in the N63 paired capture). `volatile` selects
    /// that keying.
    TemplateKeyed {
        #[serde(with = "crate::snapshot::codec::path")]
        template: PathBuf,
        #[serde(with = "crate::snapshot::codec::byte_pairs")]
        substitutions: Vec<(Vec<u8>, Vec<u8>)>,
        #[serde(with = "crate::snapshot::codec::byte_pairs")]
        keyed_substitutions: Vec<(Vec<u8>, Vec<u8>)>,
        executable: bool,
        volatile: bool,
        callback_digest: String,
    },
    /// An action whose execution is an explicit native gap (its outputs are
    /// declared and registered, e.g. workspace-status transforms).
    Unsupported { message: String },
    /// A workspace status node of a planned request (L2-W4): the stable or
    /// volatile status file, whose content is this run's workspace status.
    /// The request's finalize (crate::request) replaces it with the write
    /// of the computed status, or the failing node of a failed status; it
    /// never executes.
    WorkspaceStatus { volatile: bool },
    /// UnresolvedSymlinkAction (analysis/actions/UnresolvedSymlinkAction.java,
    /// ctx.actions.symlink(target_path = ...)): the only output, an
    /// unresolved symlink artifact, is a symlink with the literal `target`;
    /// keyed by the target and its type (computeKey :92-99), no inputs.
    /// The link text is [`unresolved_link_text`] of `target`.
    UnresolvedSymlink {
        target: String,
        target_type: SymlinkTargetType,
        /// The expanded progress message (not keyed, like Bazel).
        progress: String,
    },
    /// SourceManifestAction (SOURCE_SYMLINKS, analysis/SourceManifestAction.java):
    /// the `<executable>.runfiles_manifest` lines `path target` of a runfiles
    /// tree, sorted by path. Each entry names the input destination it links
    /// to (the target is that input's absolute path) or `None` for an empty
    /// file. Inputs are not read: like Bazel, the manifest records paths only.
    RunfilesManifest {
        #[serde(with = "crate::snapshot::codec::entries")]
        entries: RunfilesEntries,
    },
    /// SymlinkTreeAction + RunfilesTreeAction (analysis/actions/SymlinkTreeAction.java,
    /// exec/SymlinkTreeHelper.java): the only output is `<dir>/MANIFEST`, a
    /// symlink to the input manifest (SymlinkTreeHelper.linkManifest); the
    /// rest of `<dir>` (the entries' symlinks to absolute input paths, empty
    /// files, directories and the always-created `_main` directory) is
    /// published with it, plus a native sibling `executable` next to `<dir>`:
    /// a hardlink of the executable's content-addressed blob (one inode), so
    /// `$0.runfiles`, `realpath($0)` and `/proc/self/exe` all resolve to a
    /// path whose `.runfiles` sibling exists, like Bazel's output tree.
    /// `create == false` is RunfileSymlinksMode.SKIP
    /// (createMinimalRunfilesDirectory: MANIFEST and `_main` only).
    RunfilesTree {
        #[serde(with = "crate::snapshot::codec::entries")]
        entries: RunfilesEntries,
        #[serde(with = "crate::snapshot::codec::path")]
        manifest: PathBuf,
        #[serde(with = "crate::snapshot::codec::optional_path")]
        executable: Option<PathBuf>,
        create: bool,
    },
}

impl Transform {
    /// Runfiles transforms key and use their inputs' absolute paths, never
    /// their contents (only the tree's input manifest is read).
    fn reads_paths_only(&self) -> bool {
        matches!(
            self,
            Transform::RunfilesManifest { .. } | Transform::RunfilesTree { .. }
        )
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WriteAction {
    #[serde(with = "crate::snapshot::codec::bytes")]
    pub content: WriteContent,
    pub executable: bool,
}

/// A write action's content, shared by content: equal contents written by
/// different actions (the repository mapping manifests of a repository's
/// executables, identical launcher scripts) are one allocation
/// (crate::interner::shared_bytes; docs/MEMORY.md). It derefs, compares,
/// hashes and prints (`Debug`) as its bytes, and encodes as the
/// `Vec<u8>` it replaced.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct WriteContent(Arc<[u8]>);

impl WriteContent {
    /// The content's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::Deref for WriteContent {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for WriteContent {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for WriteContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0[..].fmt(f)
    }
}

impl From<Vec<u8>> for WriteContent {
    fn from(bytes: Vec<u8>) -> Self {
        WriteContent(crate::interner::shared_bytes(&bytes))
    }
}

impl From<&[u8]> for WriteContent {
    fn from(bytes: &[u8]) -> Self {
        WriteContent(crate::interner::shared_bytes(bytes))
    }
}

impl PartialEq<[u8]> for WriteContent {
    fn eq(&self, other: &[u8]) -> bool {
        self.0[..] == *other
    }
}

impl PartialEq<&[u8]> for WriteContent {
    fn eq(&self, other: &&[u8]) -> bool {
        self.0[..] == **other
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for WriteContent {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.0[..] == other[..]
    }
}

impl PartialEq<Vec<u8>> for WriteContent {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.0[..] == other[..]
    }
}

#[derive(Debug)]
pub struct ActionResult {
    pub outputs: Vec<PathBuf>,
    pub cache_hit: bool,
    /// Outputs came from the remote cache (crate::remote_cache).
    pub remote_hit: bool,
    /// The spawn ran on the remote executor (crate::remote_execution).
    pub remote_executed: bool,
    /// Declaration-order output index of each tree output: its regular files,
    /// relative to the tree root, in byte order (TreeArtifactValue children).
    pub trees: BTreeMap<usize, Vec<PathBuf>>,
    /// The SpawnResult runner name of the spawn that produced the outputs
    /// (SpawnStats, `INFO: N processes: …`): `linux-sandbox`,
    /// `processwrapper-sandbox`, `local`, `worker`, `remote`, `remote cache
    /// hit`; `None` for an action that ran no spawn (a write, a native
    /// transform: Bazel's `internal`) and for a cache hit.
    pub runner: Option<&'static str>,
    /// Additional spawns with the same runner within this logical action
    /// (JavaBuilder's successful reduced-classpath fallback). Cache hits have
    /// none. Kept separate from the one logical completion/result.
    pub additional_spawns: u8,
    /// The critical path up to and including this action
    /// (CriticalPathComputer): its execution time plus the longest of its
    /// producers'; set by crate::scheduler.
    pub critical: std::time::Duration,
}

/// A regular file's content identity; its bytes stay on disk at `path` (the
/// resolved file they are read, linked or copied from).
#[derive(Clone)]
struct Input {
    path: PathBuf,
    digest: Sha256Digest,
    size: u64,
    executable: u32,
    mode: u32,
}

impl PartialEq for Input {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
            && self.executable == other.executable
            && self.mode == other.mode
    }
}

impl Eq for Input {}

#[derive(Clone, PartialEq, Eq)]
struct Tree {
    files: BTreeMap<PathBuf, Input>,
    directories: BTreeSet<PathBuf>,
    /// The entries that are symlinks, each followed to the file or
    /// directory it resolves to (TreeArtifactValue.visitTree). A file at or
    /// below one ([`through_link`]) has the canonical path of that file as
    /// its `Input::path`; every other file is read at its own path. Empty
    /// for a published tree: publication materializes the links
    /// ([`publish_tree`]).
    links: BTreeSet<PathBuf>,
}

/// Whether `name` (a tree entry) is one of `links` or lies below one: its
/// path in the tree goes through a symlink.
fn through_link(links: &BTreeSet<PathBuf>, name: &Path) -> bool {
    !links.is_empty() && name.ancestors().any(|ancestor| links.contains(ancestor))
}

/// How [`read_tree`] treats the entries below a tree root.
#[derive(Clone, Copy)]
enum TreeRead<'a> {
    /// A published tree: regular files and directories only, as publication
    /// leaves them; a symlink there is damage.
    Published,
    /// Any other tree input (a source or repository directory): symlinks are
    /// followed like an output's.
    Input,
    /// A tree output in its action's execution root once the action ran.
    Output(OutputTree<'a>),
}

/// A tree output as ActionOutputMetadataStore.constructTreeArtifactValueFrom
/// Filesystem (skyframe/ActionOutputMetadataStore.java:245-316) reads it:
/// symlinks are followed (TreeArtifactValue.visitTree,
/// skyframe/TreeArtifactValue.java:548-592), and every
/// entry that no symlink led to is made OUTPUT_MODE before it is read
/// (`chmod && !traversedSymlink`), so a link's target keeps its own mode.
#[derive(Clone, Copy)]
struct OutputTree<'a> {
    /// Artifact.prettyPrint of the tree (its root-relative path), as in
    /// Bazel's `error while validating output tree artifact` errors.
    pretty: &'a str,
    /// The action's working directory. Genuine collects a tree after its
    /// spawn's sandbox and temporary directory are gone
    /// (AbstractSandboxSpawnRunner.runSpawn deletes the sandbox before it
    /// returns; LocalSpawnRunner its temporary directory), so a link with
    /// an absolute target in there dangles, ...
    work: &'a Path,
    /// ... except into the execution root of an unsandboxed spawn, which is
    /// genuine's own execution root (the spawn's working directory).
    execroot: Option<&'a Path>,
}

/// A source directory input as Bazel 9.3 tracks it (source directory
/// tracking is on by default in Bazel, TrackSourceDirectoriesFlag:
/// ArtifactFunction.createSourceValue fingerprints what
/// RecursiveFilesystemTraversalFunction finds below the directory): every
/// regular file and directory below it, symlinks followed — a link to a file
/// is that file at the link's path, a link to a directory is walked at the
/// link's path — and the dangling symlinks, tracked by their link text
/// (ResolvedFileFactory.danglingSymlink). Read once per process
/// ([`read_source_directory`]), like Bazel's per-build artifact value.
#[derive(Clone, PartialEq, Eq)]
struct SourceDirectory {
    /// Regular files by path relative to the directory; a file a symlink
    /// led to is read at its canonical path (the target's content and
    /// executable bits).
    files: BTreeMap<PathBuf, Input>,
    /// Every directory below the root, empty ones included
    /// (DirectoryArtifactTraversalRequest.emitEmptyDirectoryNodes).
    directories: BTreeSet<PathBuf>,
    /// Dangling symlinks: relative path -> link text.
    dangling: BTreeMap<PathBuf, PathBuf>,
    /// The directory read (never keyed): what a sandboxed spawn's
    /// execution root links ([`stage_inputs_kept`]).
    root: PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
enum Staged {
    File(Input),
    /// Shared: a published tree is read once per process and every consumer
    /// stages the same value ([`read_staged`]).
    Tree(Arc<Tree>),
    /// Shared like a tree: a source directory is read once per process.
    SourceDirectory(Arc<SourceDirectory>),
    /// An unresolved symlink artifact: its literal link text, never
    /// followed (UnresolvedSymlinkArtifactValue.getUnresolvedSymlinkTarget).
    Symlink(PathBuf),
}

/// How [`prepare`] reads an input.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputKind {
    File,
    Tree,
    SourceDirectory,
    Symlink,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    key: String,
    outputs: Vec<Output>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    // Hex encoding supports even non-UTF-8 Unix filenames.
    name: String,
    digest: String,
    mode: u32,
    tree: Option<TreeManifest>,
    /// A symlink output's hex-encoded target (Transform::Symlink).
    symlink: Option<String>,
    /// The runfiles tree published with a Transform::RunfilesTree MANIFEST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runfiles: Option<RunfilesTreeManifest>,
    /// A file left in the remote CAS (Build without the Bytes,
    /// crate::remote_outputs): no file is published until a consumer
    /// materializes it. Absent from every other manifest, so those are
    /// byte for byte what they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<RemoteRecord>,
}

/// A remote-only output's metadata: its size and when the remote cache's
/// guarantee for it ends (`--experimental_remote_cache_ttl` after it was
/// received; Unix milliseconds).
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
struct RemoteRecord {
    size: u64,
    expires: u64,
}

/// A published runfiles tree: every entry below the tree root except
/// `MANIFEST` (hex path, `dir`, `empty` or `link:<hex target>`), and the
/// executable sibling, a hardlink of the executable's store blob (hex path
/// relative to `outputs`, digest, mode).
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
struct RunfilesTreeManifest {
    entries: Vec<(String, String)>,
    sibling_file: Option<(String, String, u32)>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TreeManifest {
    files: Vec<(String, String)>,
    directories: Vec<String>,
    /// The published mode of every file that is not OUTPUT_MODE: a file a
    /// symlink led to keeps its target's executable bits (published as its
    /// `0444 | x` blob). Absent from manifests without such files, so those
    /// are byte for byte what they were before tree symlinks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modes: Vec<(String, u32)>,
}

struct WorkDir(PathBuf);

impl WorkDir {
    /// The directory, no longer removed by this guard.
    fn release(self) -> PathBuf {
        let mut guard = std::mem::ManuallyDrop::new(self);
        std::mem::take(&mut guard.0)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let mut clock = std::time::Instant::now();
        let since = clock;
        // In the background while a scheduler runs (trash).
        let _ = trash::delete_work(&self.0);
        sandbox_prof::add(sandbox_prof::REMOVE_FRESH, since);
        staging_part(PART_REMOVE, &mut clock);
    }
}

fn io_error(context: &str, path: &Path, error: io::Error) -> String {
    format!("{context} '{}': {error}", path.display())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

fn digest(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest(Sha256::digest(bytes).into())
}

/// A file's SHA-256, kept as its 32 bytes (no allocation, half the size of
/// its hex spelling: inputs fill the per-process memos). Action keys,
/// manifests and blob names spell it in lowercase hex, exactly as before.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// The lowercase hex spelling, without allocating.
    fn hex_bytes(&self) -> [u8; 64] {
        const DIGITS: &[u8] = b"0123456789abcdef";
        let mut text = [0; 64];
        for (index, byte) in self.0.iter().enumerate() {
            text[2 * index] = DIGITS[usize::from(byte >> 4)];
            text[2 * index + 1] = DIGITS[usize::from(byte & 15)];
        }
        text
    }

    fn hex(&self) -> String {
        hex(&self.0)
    }

    /// Whether `text` is exactly this digest's spelling (a manifest's).
    fn spelled(&self, text: &str) -> bool {
        self.hex_bytes().as_slice() == text.as_bytes()
    }

    /// The digest spelled `text` (64 lowercase hex digits).
    fn from_hex(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            return None;
        }
        let digit = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let mut out = [0u8; 32];
        for (index, pair) in bytes.chunks(2).enumerate() {
            out[index] = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Some(Self(out))
    }
}

impl std::fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(std::str::from_utf8(&self.hex_bytes()).expect("ASCII hex"))
    }
}

impl std::fmt::Debug for Sha256Digest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

// Length-prefix every field, including list lengths, to avoid concatenation
// collisions and make the key independent of input/output declaration order.
fn frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn frame_count(hash: &mut Sha256, count: usize) {
    frame(hash, &(count as u64).to_le_bytes());
}

pub(crate) fn validate_relative(path: &Path) -> Result<(), String> {
    // Byte-wise: no empty component (no leading, trailing or repeated
    // separator), no `.` or `..` and no NUL is exactly a relative path whose
    // components are all normal and which `Path::components` spells back byte
    // for byte (so byte equality is path equality for admitted paths).
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes
            .split(|&b| b == b'/')
            .any(|c| c.is_empty() || c == b"." || c == b"..")
    {
        return Err(format!(
            "unsafe mapped path '{}' (expected relative normal components)",
            path.display()
        ));
    }
    Ok(())
}

/// `Path::cmp` of two paths [`validate_relative`] admitted (relative, every
/// component normal, single separators), from the bytes: byte order with
/// the separator below every other byte. At the first differing byte a
/// separator ends the shorter of two components, which sorts first, as a
/// path that ends there does.
fn compare_relative(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let rank = |byte: u8| {
        if byte == b'/' { 0 } else { u16::from(byte) + 1 }
    };
    match a.iter().zip(b).position(|(x, y)| x != y) {
        Some(at) => rank(a[at]).cmp(&rank(b[at])),
        None => a.len().cmp(&b.len()),
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

// Check all ancestors, not just the leaf: dir/link/file must not escape via
// dir/link. This intentionally rejects source paths through symlink directories.
// `cache` is the canonical cache root when the caller has one: a cache-owned
// path then skips the directories this process already verified
// ([`owned_no_linked_ancestor`]). Any failure, and every other path, takes
// the full walk, so errors are reported exactly as without the memo.
fn no_linked_ancestor(path: &Path, cache: Option<&Path>) -> Result<fs::Metadata, String> {
    checked_path(path, cache, None)
}

/// [`no_linked_ancestor`], where `leaf` is the caller's lstat of `path`,
/// taken just before: the memoized check uses it instead of inspecting the
/// leaf again (the full walk ignores it).
fn checked_path(
    path: &Path,
    cache: Option<&Path>,
    leaf: Option<fs::Metadata>,
) -> Result<fs::Metadata, String> {
    if let Some(root) = cache {
        let checked = if owned_by(Some(root), path) {
            owned_no_linked_ancestor(path, root, leaf)
        } else {
            source_no_linked_ancestor(path, leaf)
        };
        if let Some(metadata) = checked {
            return Ok(metadata);
        }
    }
    #[cfg(test)]
    FULL_ANCESTOR_WALKS.with(|walks| walks.set(walks.get() + 1));
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        let metadata =
            fs::symlink_metadata(&prefix).map_err(|e| io_error("cannot inspect", &prefix, e))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("symlink is not allowed: '{}'", prefix.display()));
        }
    }
    fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))
}

/// Cache-owned directories verified by lstat to be real directories, each
/// together with every directory between it and the cache root. They stay
/// real directories while this process runs: the cache root is canonical,
/// and below `actions/`, `cas/` and the published trees of the repository
/// tree stores ([`REPOSITORY_TREE_STORES`], [`repository_tree_rest`]: a
/// 64-hex identity, never a sibling name beside the trees, which is a link)
/// bazel-rs only creates real directories (published outputs move into
/// place by rename; repository trees are content-addressed and only ever
/// replaced as a whole by a tree of the same content). The execution roots under `work/` and the rest of
/// `repositories/` (where repository rules and module extensions run
/// arbitrary code: `modextwd/`, the repository directories `external/`) are
/// never remembered.
/// Other writers racing these checks are outside the module's trust model.
fn verified_directories() -> &'static Shards<FxHashSet<PathBuf>> {
    static MEMO: OnceLock<Shards<FxHashSet<PathBuf>>> = OnceLock::new();
    MEMO.get_or_init(Shards::new)
}

fn directory_verified(path: &Path) -> bool {
    verified_directories()
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(path)
}

fn remember_directory(path: PathBuf) {
    let mut memo = verified_directories()
        .of(&path)
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if memo.len() >= DIRECTORY_MEMO_LIMIT / SHARDS {
        memo.clear();
    }
    memo.insert(path);
}

/// Shards of a per-process memo keyed by path: a warm build's workers look
/// up its memos hundreds of thousands of times at once, and one lock's
/// shared counter would bounce between all their cores. Each shard keeps
/// the memo's cap divided by [`SHARDS`].
struct Shards<T>(Vec<RwLock<T>>);

const SHARDS: usize = 64;

impl<T: Default> Shards<T> {
    fn new() -> Self {
        Self((0..SHARDS).map(|_| RwLock::default()).collect())
    }

    /// The shard of `path`: FNV-1a of its last 64 bytes (paths share long
    /// prefixes).
    fn of(&self, path: &Path) -> &RwLock<T> {
        let bytes = path.as_os_str().as_bytes();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in &bytes[bytes.len().saturating_sub(64)..] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        &self.0[(hash % SHARDS as u64) as usize]
    }

    fn of_hash(&self, hash: u64) -> &RwLock<T> {
        &self.0[crate::fast_hash::shard_of(hash, SHARDS)]
    }

    fn all(&self) -> impl Iterator<Item = &RwLock<T>> {
        self.0.iter()
    }
}

/// A repository tree file as this process verified it at staging
/// ([`stage_tree_link`]): its state, change time and the digest it was
/// found to hold.
#[derive(Clone, Copy, PartialEq, Eq)]
struct VerifiedTreeFile {
    state: InodeState,
    ctime: (i64, i64),
    digest: Sha256Digest,
}

/// Repository tree files verified at staging in a settled state (their
/// modification and change times older than the racy margin of
/// [`settled`]), by path: later stagings of the file take that state
/// instead of inspecting it again, and the check after the process
/// ([`check_staged`]) compares the file's state and change time with it — a
/// file changed in any way since (also rewritten in place with its size
/// and modification time restored: its change time moves) fails the
/// action, unless its content is still the keyed one. An entry goes when a
/// check finds its file in another state.
fn verified_tree_files() -> &'static Shards<FxHashMap<PathBuf, VerifiedTreeFile>> {
    static MEMO: OnceLock<Shards<FxHashMap<PathBuf, VerifiedTreeFile>>> = OnceLock::new();
    MEMO.get_or_init(Shards::new)
}

fn verified_tree_file(path: &Path) -> Option<VerifiedTreeFile> {
    verified_tree_files()
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied()
}

fn remember_tree_file(path: &Path, verified: VerifiedTreeFile) {
    let mut memo = verified_tree_files()
        .of(path)
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if memo.len() >= FILE_MEMO_LIMIT / SHARDS {
        memo.clear();
    }
    memo.insert(path.to_path_buf(), verified);
}

fn forget_tree_file(path: &Path) {
    let shard = verified_tree_files().of(path);
    if shard
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(path)
    {
        shard
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }
}

/// Whether `bytes` spell a plain absolute path: a leading `/`, no empty
/// component (`//`), no `.` component and no trailing separator — exactly
/// the absolute paths that `Path::components` rebuilds byte for byte (`..`
/// stays a component). The canonical cache root and planned inputs are
/// spelled so; for two plain paths, `Path::strip_prefix` and the components
/// of its result follow from the bytes ([`plain_rest`]), without parsing
/// components or allocating (the per-input checks of a 6,000-input action).
pub(crate) fn plain(bytes: &[u8]) -> bool {
    bytes.first() == Some(&b'/')
        && !bytes.ends_with(b"/")
        && !bytes.ends_with(b"/.")
        && !bytes.windows(2).any(|pair| pair == b"//")
        && !bytes.windows(3).any(|triple| triple == b"/./")
}

/// For [`plain`] `root` and `path`: the bytes of `path.strip_prefix(root)`
/// when `path` lies strictly below `root` (its components are then the
/// `/`-separated names, none empty), else `None`.
pub(crate) fn plain_rest<'a>(root: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    path.strip_prefix(root)?.strip_prefix(b"/")
}

/// Whether `/`-separated names include `..`.
pub(crate) fn has_parent_name(names: &[u8]) -> bool {
    names.split(|byte| *byte == b'/').any(|name| name == b"..")
}

/// The names of `path` below `root`, `/`-separated, when `path` lies
/// strictly below `root` and every component after it is a normal name.
fn relative_names(path: &Path, root: &Path) -> Option<Vec<u8>> {
    let relative = path.strip_prefix(root).ok()?;
    let mut names = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        if !names.is_empty() {
            names.push(b'/');
        }
        names.extend_from_slice(name.as_bytes());
    }
    (!names.is_empty()).then_some(names)
}

/// The content-addressed repository tree stores below the cache root:
/// `<store>/<identity>/...` holds a tree that is verified when it is
/// materialized and only ever replaced as a whole, by a tree of the same
/// content. They are the registry module trees (crate::materializer), the
/// results of repository rules (crate::repository_store), Git sources
/// (crate::git_source) and the embedded `bazel_tools` (crate::builtin_tools).
/// Nothing else below `repositories/` is such a store: module extensions and
/// repository rules run arbitrary code in `modextwd/` and in the repository
/// directories `external/<name>` (crate::repository_slots: a link to a tree,
/// or mutable), and downloads, locks, manifests and specification pointers
/// are no trees.
const REPOSITORY_TREE_STORES: [&[u8]; 4] = [
    b"repositories/trees",
    b"repositories/direct/trees",
    b"repositories/git/trees",
    b"repositories/builtins/trees",
];

/// For the `/`-separated names `rest` of a path below the cache root: the
/// names below `<identity>` when the path lies in a published tree of a
/// repository tree store ([`REPOSITORY_TREE_STORES`]; empty for the tree's
/// root itself), else `None`. A tree is named by its 64-hex identity: never
/// the stores' temporary entries (`.stage-*`, `.trash-*`), registry tree
/// manifests (`<identity>.json`) or the sibling names beside the trees
/// (links by canonical name, docs/REPOSITORY_SIBLING_NAMES.md).
pub(crate) fn repository_tree_rest(rest: &[u8]) -> Option<&[u8]> {
    let below = REPOSITORY_TREE_STORES
        .iter()
        .find_map(|store| rest.strip_prefix(*store)?.strip_prefix(b"/"))?;
    let (identity, below) = match below.iter().position(|byte| *byte == b'/') {
        Some(at) => (&below[..at], &below[at + 1..]),
        None => (below, &below[below.len()..]),
    };
    (identity.len() == 64
        && identity
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)))
    .then_some(below)
}

/// Whether the names `rest` (below the cache root, no `..`) lie where the
/// directory memo may remember directories: `actions/`, `cas/` and the
/// published repository trees.
fn owned_area_rest(rest: &[u8]) -> bool {
    matches!(
        rest.split(|byte| *byte == b'/').next(),
        Some(b"actions" | b"cas")
    ) || repository_tree_rest(rest).is_some()
}

/// [`owned_no_linked_ancestor`]'s qualification of `path` below the
/// canonical cache root `root`: in `actions/`, `cas/` or a published
/// repository tree ([`owned_area_rest`]), spelled exactly as its normal
/// components (no `.`, `..`, repeated or trailing separator).
fn owned_area(path: &Path, root: &Path) -> bool {
    let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
    if !plain(root_bytes) {
        return owned_area_by_components(path, root);
    }
    // Spelled as its components: plain as well.
    plain(bytes)
        && plain_rest(root_bytes, bytes)
            .is_some_and(|rest| !has_parent_name(rest) && owned_area_rest(rest))
}

/// [`owned_area`] below a `root` that is not [`plain`], by components.
fn owned_area_by_components(path: &Path, root: &Path) -> bool {
    relative_names(path, root).is_some_and(|names| owned_area_rest(&names))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

/// The memoized part of [`no_linked_ancestor`] for `path` below the
/// canonical cache root `root` that qualifies ([`owned_area`]). The root and
/// its ancestors are real directories: the caller canonicalized the root
/// for this action. Directories below it are lstat'ed once per process; the
/// leaf is always inspected (or `leaf`, the caller's lstat of it, is used).
/// `None` when the path does not qualify or anything fails, so that the full
/// walk produces the result (and the exact error) it always did.
fn owned_no_linked_ancestor(
    path: &Path,
    root: &Path,
    leaf: Option<fs::Metadata>,
) -> Option<fs::Metadata> {
    if !owned_area(path, root) {
        return None;
    }
    let parent = path.parent()?;
    if parent != root && !directory_verified(parent) && !verify_directories(parent, root) {
        let mut prefix = root.to_path_buf();
        for component in parent.strip_prefix(root).ok()?.components() {
            prefix.push(component);
            if directory_verified(&prefix) {
                continue;
            }
            // lstat: a symlink is never a directory here.
            if !fs::symlink_metadata(&prefix).ok()?.is_dir() {
                return None;
            }
            remember_directory(prefix.clone());
        }
    }
    let metadata = match leaf {
        Some(metadata) => metadata,
        None => fs::symlink_metadata(path).ok()?,
    };
    if metadata.file_type().is_symlink() {
        return None;
    }
    if metadata.is_dir() {
        remember_directory(path.to_path_buf());
    }
    Some(metadata)
}

/// Directories outside the cache (the workspace's source directories,
/// local repositories) found to be real directories by lstat, each together
/// with every directory above it, in this process: like Bazel's per-build
/// file system values (FileValue of each ancestor, computed once per
/// build), each is inspected once per command instead of once per action
/// input (a warm TypeScript build reads its sources ~90k times through ten
/// ancestors each). A directory replaced by a symlink while the command
/// runs, after this first look, is not re-detected by the command; inputs
/// are still read (and staged) by their own lstat and digest.
fn source_directories() -> &'static Shards<FxHashSet<PathBuf>> {
    static MEMO: OnceLock<Shards<FxHashSet<PathBuf>>> = OnceLock::new();
    MEMO.get_or_init(Shards::new)
}

/// The memoized [`no_linked_ancestor`] of a [`plain`] path outside the cache
/// root ([`source_directories`]); the leaf is always inspected (or `leaf`,
/// the caller's lstat of it, is used). `None` when the path is not plain or
/// anything fails, so that the full walk produces the result (and the exact
/// error) it always did.
fn source_no_linked_ancestor(path: &Path, leaf: Option<fs::Metadata>) -> Option<fs::Metadata> {
    let bytes = path.as_os_str().as_bytes();
    if !plain(bytes) || has_parent_name(bytes) {
        return None;
    }
    let parent = path.parent()?;
    let verified = |directory: &Path| {
        source_directories()
            .of(directory)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(directory)
    };
    if !verified(parent) {
        // The directories from the top, skipping those already verified.
        let mut prefix = PathBuf::from("/");
        for component in parent.strip_prefix("/").ok()?.components() {
            prefix.push(component);
            if verified(&prefix) {
                continue;
            }
            // lstat: a symlink is never a directory here.
            if !fs::symlink_metadata(&prefix).ok()?.is_dir() {
                return None;
            }
            let mut memo = source_directories()
                .of(&prefix)
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if memo.len() >= DIRECTORY_MEMO_LIMIT / SHARDS {
                memo.clear();
            }
            memo.insert(prefix.clone());
        }
    }
    let metadata = match leaf {
        Some(metadata) => metadata,
        None => fs::symlink_metadata(path).ok()?,
    };
    if metadata.file_type().is_symlink() {
        return None;
    }
    Some(metadata)
}

/// Verify (and remember) every directory from `directory` up to the cache
/// root `root` that is not verified yet: the deepest verified one is opened
/// (`O_PATH`), and each directory below it relative to its parent's
/// descriptor, never through a symlink (`O_NOFOLLOW | O_DIRECTORY`), instead
/// of an lstat of each one's absolute path. Each action entry's directories
/// are new to a warm build, and on overlay filesystems absolute-path lookups
/// serialize across threads (crate::dir_stamps). Any failure leaves the
/// per-directory walk to decide (and to report).
fn verify_directories(directory: &Path, root: &Path) -> bool {
    let Ok(below) = directory.strip_prefix(root) else {
        return false;
    };
    let names: Vec<&OsStr> = below.iter().collect();
    // The deepest verified directory (the root at the least).
    let mut start = names.len();
    let mut base = directory.to_path_buf();
    while start > 0 {
        base.pop();
        start -= 1;
        if base == root || directory_verified(&base) {
            break;
        }
    }
    let Ok(mut parent) = crate::dir_stamps::open_directory(None, &base) else {
        return false;
    };
    for name in &names[start..] {
        let Ok(opened) = crate::dir_stamps::open_directory(Some(&parent), Path::new(name)) else {
            return false;
        };
        base.push(name);
        remember_directory(base.clone());
        parent = opened;
    }
    true
}

fn regular_file(path: &Path, cache: Option<&Path>) -> Result<fs::Metadata, String> {
    regular_file_known(path, cache, None)
}

/// [`regular_file`] with the caller's lstat of `path` ([`checked_path`]).
fn regular_file_known(
    path: &Path,
    cache: Option<&Path>,
    leaf: Option<fs::Metadata>,
) -> Result<fs::Metadata, String> {
    let metadata = checked_path(path, cache, leaf)?;
    if !metadata.is_file() {
        return Err(format!("expected regular file: '{}'", path.display()));
    }
    Ok(metadata)
}

fn real_directory(path: &Path, cache: Option<&Path>) -> Result<fs::Metadata, String> {
    let metadata = no_linked_ancestor(path, cache)?;
    if !metadata.is_dir() {
        return Err(format!("expected directory: '{}'", path.display()));
    }
    Ok(metadata)
}

/// Identity of a file state for the digest memo, after Bazel's
/// DigestUtils.CacheKey (vfs/DigestUtils.java:36-60: node id, change time,
/// modification time and size). The executor's own files (`owned`: store
/// blobs, published outputs and execution-root outputs, below the cache
/// root) leave out the change time: every link() to a blob moves it
/// (staging links blobs constantly), while their bytes stay the same. They
/// keep their birth time in its place (`(0, 0)` where the filesystem
/// reports none): link() leaves it alone, and a new file gets a new one —
/// a later one only once the state is settled ([`settled`]). The kind is
/// part of the key, so a birth time never matches a change time. (The
/// persistent memo keys repository tree files by their change time:
/// [`hash_file_from`].)
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct FileKey {
    owned: bool,
    device: u64,
    inode: u64,
    size: u64,
    mtime: (i64, i64),
    /// The change time, or an owned file's birth time.
    ctime: (i64, i64),
}

/// A file's birth time as (seconds, nanoseconds), where the filesystem
/// reports one.
fn birth_time(metadata: &fs::Metadata) -> Option<(i64, i64)> {
    let birth = metadata
        .created()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    Some((
        i64::try_from(birth.as_secs()).ok()?,
        i64::from(birth.subsec_nanos()),
    ))
}

fn file_key(metadata: &fs::Metadata, owned: bool) -> FileKey {
    FileKey {
        owned,
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.size(),
        mtime: (metadata.mtime(), metadata.mtime_nsec()),
        ctime: if owned {
            birth_time(metadata).unwrap_or((0, 0))
        } else {
            (metadata.ctime(), metadata.ctime_nsec())
        },
    }
}

/// Sharded per-process digest memo: lookups and insertions touch only one of
/// [`SHARDS`] shards instead of contending on a single global `RwLock`.
struct DigestMemo {
    /// States read when they were settled ([`settled`]): no file created
    /// or changed after that read can show such a state again, so it names
    /// one inode with one content for good and answers for every path of
    /// that inode (a published output and its blob).
    settled: Shards<FxHashMap<FileKey, Sha256Digest>>,
    /// By path, racy states whose content this process established on that
    /// very path ([`remember_produced`]): a store blob it validated or
    /// created and a published output it linked to such a blob.
    produced: Shards<FxHashMap<PathBuf, (FileKey, Sha256Digest)>>,
    /// The produced paths below each action entry (`actions/<key>`).
    entries: Shards<FxHashMap<PathBuf, Vec<PathBuf>>>,
}

fn file_key_hash(key: &FileKey) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = crate::fast_hash::FxHasher::default();
    key.hash(&mut hasher);
    hasher.finish()
}

fn digest_memo() -> &'static DigestMemo {
    static MEMO: OnceLock<DigestMemo> = OnceLock::new();
    MEMO.get_or_init(|| DigestMemo {
        settled: Shards::new(),
        produced: Shards::new(),
        entries: Shards::new(),
    })
}

/// The digest this process knows for `path` in the state `key`, and
/// whether it knows it from a settled state.
fn memoized(path: &Path, key: &FileKey) -> Option<(Sha256Digest, bool)> {
    let memo = digest_memo();
    if let Some(digest) = memo
        .settled
        .of_hash(file_key_hash(key))
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
    {
        return Some((*digest, true));
    }
    memo.produced
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .filter(|(state, _)| state == key)
        .map(|(_, digest)| (*digest, false))
}

fn memoized_digest(path: &Path, key: &FileKey) -> Option<Sha256Digest> {
    memoized(path, key).map(|(digest, _)| digest)
}

/// Remember the digest of a settled state ([`DigestMemo::settled`]).
fn remember_settled(key: FileKey, digest: Sha256Digest) {
    let mut shard = digest_memo()
        .settled
        .of_hash(file_key_hash(&key))
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if shard.len() >= DIGEST_MEMO_LIMIT / SHARDS {
        shard.clear();
    }
    shard.insert(key, digest);
}

/// Remember that `path` — a store blob this process validated or created,
/// or (`entry`: its action entry) a published output it linked to such a
/// blob — has `digest` in the state `key` ([`DigestMemo::produced`]).
fn remember_produced(path: &Path, key: FileKey, digest: Sha256Digest, entry: Option<&Path>) {
    let memo = digest_memo();
    let inserted = {
        let mut shard = memo
            .produced
            .of(path)
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if shard.len() >= DIGEST_MEMO_LIMIT / SHARDS && !shard.contains_key(path) {
            shard.clear();
        }
        shard.insert(path.to_path_buf(), (key, digest)).is_none()
    };
    if inserted && let Some(entry) = entry {
        let mut entries = memo
            .entries
            .of(entry)
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if entries.len() >= DIGEST_MEMO_LIMIT / SHARDS && !entries.contains_key(entry) {
            entries.clear();
        }
        entries
            .entry(entry.to_path_buf())
            .or_default()
            .push(path.to_path_buf());
    }
}

/// This process is about to remove or replace `path` (an invalid store
/// blob): forget what it knew of the file there, also its not yet saved
/// persistent record and its file memo entry.
fn forget_produced(path: &Path) {
    digest_memo()
        .produced
        .of(path)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    if let Some(table) = digest_table() {
        table.forget(path);
    }
    file_memo()
        .of(path)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
}

/// This process is about to remove the action entry `entry`
/// (`actions/<key>`, to publish it again): forget the published outputs it
/// produced below it, also their not yet saved persistent records.
fn forget_published(entry: &Path) {
    let memo = digest_memo();
    let paths = memo
        .entries
        .of(entry)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(entry)
        .unwrap_or_default();
    if paths.is_empty() {
        return;
    }
    for path in &paths {
        memo.produced
            .of(path)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }
    if let Some(table) = digest_table() {
        for path in &paths {
            table.forget(path);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook: the persistent digest memo this thread's executor uses
    /// instead of the installed one ([`digest_table`]).
    static TEST_TABLE: std::cell::Cell<Option<&'static crate::digest_memo::Table>> =
        const { std::cell::Cell::new(None) };
}

/// [`READ_HOOK`]'s callback.
#[cfg(test)]
type ReadHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Test hook: called with the path once [`hash_file_from`] has read a
    /// file, before it compares the file's state with the one it started
    /// from (another process linking or rewriting it during the read).
    static READ_HOOK: std::cell::RefCell<Option<ReadHook>> =
        const { std::cell::RefCell::new(None) };
}

/// The end of [`hash_file_from`]'s error for a file whose state (its change
/// time included, unless the executor owns it) moved while it was read.
const CHANGED_WHILE_READ: &str = "changed while it was being read";

/// How often [`hash_linked_file`] reads a file again whose change time alone
/// moved during the read.
const LINKED_READ_ATTEMPTS: u32 = 10;

/// [`hash_file_from`] (keyed by the change time, not owned) of a file other
/// processes may hardlink while it is read: a repository tree file or a
/// live source staged as a link to it, which a tool such as bazel_lib's
/// copy_to_directory (`hardlink = "on"`: rules_oci's pulled image layouts)
/// links into its output while another action of the same files —
/// another configuration of it — reads or checks them. link() and unlink()
/// move the change time without touching the bytes, so such a read is
/// repeated (up to [`LINKED_READ_ATTEMPTS`] reads) while the file keeps its
/// device, inode, size, modification time and mode. Only a read during
/// which the change time stayed put gives a digest: an in-place rewrite that
/// restored the size and modification time is read again, never taken for
/// the old content.
fn hash_linked_file(
    path: &Path,
    metadata: fs::Metadata,
) -> Result<(Sha256Digest, fs::Metadata), String> {
    let mut before = metadata;
    let mut attempts = 1;
    loop {
        match hash_file_from(path, before.clone(), false, false) {
            Err(error)
                if error.ends_with(CHANGED_WHILE_READ) && attempts < LINKED_READ_ATTEMPTS =>
            {
                let now =
                    fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))?;
                if now.dev() != before.dev() || inode_state(&now) != inode_state(&before) {
                    return Err(error);
                }
                attempts += 1;
                before = now;
            }
            result => return result,
        }
    }
}

/// The persistent digest memo of this command (crate::digest_memo::installed).
fn digest_table() -> Option<&'static crate::digest_memo::Table> {
    #[cfg(test)]
    if let Some(table) = TEST_TABLE.with(std::cell::Cell::get) {
        return Some(table);
    }
    crate::digest_memo::installed()
}

/// Whether a file state was settled at `start`: its modification time and
/// its change time — for one of the executor's own files (`owned`) its
/// birth time instead, or where the filesystem reports none its change
/// time — at least crate::digest_memo::RACY_MARGIN older ("racy git",
/// crate::digest_memo::settled). A file changed or created after `start`
/// necessarily carries a later timestamp, so no other content can ever show
/// a settled state again, not even after its inode number is reused. An
/// owned file is not judged by its change time, which every link() to it
/// moves while its bytes stay the same; and a modification time alone never
/// settles a file (`touch -d`, `cp -p` and archive extraction give new
/// files old ones).
fn settled(metadata: &fs::Metadata, start: SystemTime, owned: bool) -> bool {
    crate::digest_memo::settled(metadata, start, owned)
}

/// Streamed SHA-256 of a regular file. The file must not change while it is
/// read. `publishing`: an execution-root output being published, hashed
/// without being remembered by its path (see [`hash_file_from`]).
#[cfg(test)]
fn hash_file(
    path: &Path,
    owned: bool,
    publishing: bool,
) -> Result<(Sha256Digest, fs::Metadata), String> {
    let before = fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))?;
    hash_file_from(path, before, owned, publishing)
}

/// [`hash_file`] with `before`, the caller's lstat of `path` (taken just
/// before: the file must not change from then on). The digest comes from
/// the per-process memo ([`DigestMemo`]: a settled state of the inode on
/// any path, or what this process produced at this very path), else from
/// the persistent memo of this path in exactly this state (crate::digest_memo,
/// when the command installed one), else from reading the file; the state
/// read is remembered when it was settled ([`settled`]), in the persistent
/// memo as well for paths that recur across processes (never an execution
/// root).
///
/// `publishing`: `path` is an execution-root output being published. Its
/// path goes away with the execution root, so neither memo is consulted by
/// it or remembers it; the caller passes the returned state on to the blob
/// it links ([`ensure_blob_hashed`]), and the published path is remembered
/// once it links that blob ([`remember_published`]).
///
/// The persistent memo keys a file of a repository tree store by its change
/// time, unlike the per-process memo (crate::digest_memo::Area::Tree): this
/// command verified the trees it materialized, but a published symlink
/// output can still point into a tree identity that no command verifies any
/// more, where an in-place edit can keep the size and restore the mtime.
/// Such a file enters the persistent memo only from a read of a state
/// settled by both times and left unchanged by the read — never as trusted
/// and never from a per-process entry, which outlives such an edit made
/// while the command runs.
fn hash_file_from(
    path: &Path,
    before: fs::Metadata,
    owned: bool,
    publishing: bool,
) -> Result<(Sha256Digest, fs::Metadata), String> {
    thread_local! {
        /// Reusable read scratch buffer per worker thread, avoiding a heap
        /// allocation + zero-fill on every hashed file.
        static HASH_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = file_key(&before, owned);
    // (table, its key, whether `path` is a repository tree file).
    let table = digest_table().filter(|_| !publishing).and_then(|table| {
        let tree = owned && table.area(path) == crate::digest_memo::Area::Tree;
        Some((
            table,
            crate::digest_memo::Key::of(&before, owned && !tree)?,
            tree,
        ))
    });
    if let Some((digest, settled_state)) = memoized(path, &key) {
        // A settled state this process read, maybe through another path (a
        // published output and its blob): record it under this one too
        // (trusted: derived knowledge, which never causes a save by itself).
        // Not a tree file (see above). A produced path was recorded when it
        // was produced.
        if settled_state && let Some((table, table_key, false)) = &table {
            table.remember(path, *table_key, digest.0, true);
        }
        return Ok((digest, before));
    }
    if let Some((table, table_key, _)) = &table
        && let Some(sha256) = table.lookup(path, table_key)
    {
        // A record of this path in exactly this state. It answers for other
        // paths of the inode only once the state is settled.
        let digest = Sha256Digest(sha256);
        if settled(&before, SystemTime::now(), owned) {
            remember_settled(key, digest);
        }
        return Ok((digest, before));
    }
    crate::digest_memo::count_hashed(crate::digest_memo::Use::Action, before.size());
    let start = SystemTime::now();
    let mut file =
        crate::fd_budget::open_reader(path).map_err(|e| io_error("cannot read", path, e))?;
    let mut hash = Sha256::new();
    let capacity = usize::try_from(before.size()).map_or(BUFFER_BYTES, |size| {
        size.saturating_add(1).min(BUFFER_BYTES)
    });
    HASH_BUF.with(|buf| -> Result<(), String> {
        let mut buffer = buf.borrow_mut();
        if buffer.len() < capacity {
            buffer.resize(capacity, 0);
        }
        let slice = &mut buffer[..capacity];
        loop {
            let count = file
                .read(slice)
                .map_err(|e| io_error("cannot read", path, e))?;
            if count == 0 {
                break;
            }
            hash.update(&slice[..count]);
        }
        Ok(())
    })?;
    #[cfg(test)]
    READ_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(path);
        }
    });
    let after = file
        .metadata()
        .map_err(|e| io_error("cannot inspect", path, e))?;
    if file_key(&after, owned) != key {
        return Err(format!("input '{}' {CHANGED_WHILE_READ}", path.display()));
    }
    let digest = Sha256Digest(hash.finalize().into());
    let settled_state = settled(&after, start, owned);
    if settled_state {
        remember_settled(key, digest);
    }
    match table {
        // A tree file: settled by its change time as well, which the read
        // left unchanged; never trusted.
        Some((table, table_key, true)) => {
            if settled(&after, start, false)
                && crate::digest_memo::Key::of(&after, false) == Some(table_key)
            {
                table.remember(path, table_key, digest.0, false);
            }
        }
        Some((table, table_key, false)) if settled_state => {
            table.remember(path, table_key, digest.0, false);
        }
        _ => {}
    }
    Ok((digest, before))
}

/// The SHA-256 of source file `path` whose (followed) metadata is
/// `metadata`, through the digest memos like an action input's
/// (crate::affected's target digests).
pub fn source_file_digest(path: &Path, metadata: fs::Metadata) -> Result<[u8; 32], String> {
    hash_file_from(path, metadata, false, false).map(|(digest, _)| digest.0)
}

/// The SHA-256 this process already knows for the regular file `path`
/// whose (followed) metadata is `metadata`, without reading it — for the
/// files the build event file reports (crate::bep): an output linked into
/// the execution root's output tree (one inode with its published output
/// `entry`, `actions/<key>/outputs/<exec path>`), a published output itself
/// (`entry` is `path`), or a source file (`entry` is `None`).
///
/// It answers from what the executor established this command, like
/// [`hash_file_from`] does for an action input: a settled state of the inode
/// (on any path), the state this process produced at `entry`, the published
/// output `entry` it validated in a cache check (the output memo, which the
/// output tree trusts the same way: [`published_kind`]) when `path` is
/// still that inode, or the
/// persistent memo's record of `entry` (keyed by birth time: one inode
/// state, so it vouches for every link of it) or of `path` itself in
/// exactly this state. `None` when nothing is known; the caller reads the
/// file.
pub fn known_file_digest(
    path: &Path,
    metadata: &fs::Metadata,
    entry: Option<&Path>,
) -> Option<[u8; 32]> {
    if !metadata.is_file() {
        return None;
    }
    let owned = file_key(metadata, true);
    if let Some(entry) = entry
        && let Some(digest) = memoized_digest(entry, &owned)
    {
        return Some(digest.0);
    }
    // A published output this process validated in a cache check (the
    // output memo), still that inode with that modification time.
    if let Some(entry) = entry
        && let Some(PublishedValue::File(input, Some((device, inode, mtime)))) =
            memoized_output(entry)
        && (device, inode, mtime)
            == (
                metadata.dev(),
                metadata.ino(),
                (metadata.mtime(), metadata.mtime_nsec()),
            )
        && input.size == metadata.size()
    {
        return Some(input.digest.0);
    }
    let foreign = file_key(metadata, false);
    if let Some(digest) = memoized_digest(path, &foreign) {
        return Some(digest.0);
    }
    let table = digest_table()?;
    if let Some(entry) = entry
        && let Some(key) = crate::digest_memo::Key::of(metadata, true)
        && let Some(sha256) = table.lookup(entry, &key)
    {
        return Some(sha256);
    }
    let key = crate::digest_memo::Key::of(metadata, false)?;
    table.lookup(path, &key)
}

/// After publication: `path`, a published output file below the action
/// entry `entry` with the content of `input` (its digest and executable
/// bits), is remembered ([`remember_owned`]) — so that its consumers in
/// this process and the next command's cache check do not read it again —
/// when it is the inode of that content's store blob in the state this
/// process validated or created the blob in: the blob is the proof of its
/// content, and keeps the inode number from being reused. Otherwise (a
/// filesystem without hardlinks) it is read when it is used.
fn remember_published(cas: &Path, entry: &Path, path: &Path, input: &Input) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_file()
        && memoized_digest(&blob_path(cas, input), &file_key(&metadata, true)) == Some(input.digest)
    {
        remember_owned(path, &metadata, input.digest, Some(entry));
    }
}

/// Remember that the cache-owned file `path` — a store blob this process
/// validated or created, or (`entry`: its action entry) a published output
/// linked to such a blob — has `digest` in the state `metadata` (its lstat,
/// taken after this process established the content): a settled state for
/// every path of its inode, a racy one by this path only
/// ([`DigestMemo::produced`]); and in the persistent memo (trusted: derived
/// from what this process knows; it never causes a save by itself).
fn remember_owned(
    path: &Path,
    metadata: &fs::Metadata,
    digest: Sha256Digest,
    entry: Option<&Path>,
) {
    let key = file_key(metadata, true);
    if settled(metadata, SystemTime::now(), true) {
        remember_settled(key, digest);
    } else {
        remember_produced(path, key, digest, entry);
    }
    if let Some(table) = digest_table()
        && let Some(table_key) = crate::digest_memo::Key::of(metadata, true)
    {
        table.remember(path, table_key, digest.0, true);
    }
}

fn owned_by(root: Option<&Path>, path: &Path) -> bool {
    root.is_some_and(|root| {
        let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
        if plain(root_bytes) && plain(bytes) {
            bytes == root_bytes || plain_rest(root_bytes, bytes).is_some()
        } else {
            path.starts_with(root)
        }
    })
}

/// Whether `path` is `<root>/actions` or below it (`Path::starts_with`).
fn in_actions(root: &Path, path: &Path) -> bool {
    let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
    if plain(root_bytes) && plain(bytes) {
        plain_rest(root_bytes, bytes)
            .is_some_and(|rest| rest == b"actions" || rest.starts_with(b"actions/"))
    } else {
        path.starts_with(root.join("actions"))
    }
}

/// Follow published symlink outputs (`<root>/actions/.../outputs/...`, see
/// Transform::Symlink) to the file or directory they name. Any other symlink
/// is left for the regular-file checks to reject. Also returns the lstat of
/// the resolved path when this took one (a published path that is no
/// symlink), so that the caller need not inspect it again.
fn resolve_published(
    path: &Path,
    root: Option<&Path>,
) -> Result<(PathBuf, Option<fs::Metadata>), String> {
    let Some(root) = root else {
        return Ok((path.to_path_buf(), None));
    };
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINK_DEPTH {
        if !in_actions(root, &current) {
            return Ok((current, None));
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if let Some(parent) = current.parent() {
                    // A directory this process verified is not inspected
                    // again (owned_no_linked_ancestor remembers it).
                    if !(owned_area(parent, root) && directory_verified(parent)) {
                        no_linked_ancestor(parent, Some(root))?;
                    }
                }
                let target = fs::read_link(&current)
                    .map_err(|e| io_error("cannot read link", &current, e))?;
                if !target.is_absolute() {
                    return Err(format!(
                        "published symlink '{}' has a relative target",
                        current.display()
                    ));
                }
                current = target;
            }
            Ok(metadata) => return Ok((current, Some(metadata))),
            Err(_) => return Ok((current, None)),
        }
    }
    Err(format!(
        "too many levels of published symlinks: '{}'",
        path.display()
    ))
}

/// Regular files of the cache's immutable stores ([`store_file`]) as the
/// first reader in this process read them, by path: later consumers stage
/// the same content identity without inspecting the file again, like Bazel's
/// per-build file metadata.
fn file_memo() -> &'static Shards<FxHashMap<PathBuf, StoreFile>> {
    static MEMO: OnceLock<Shards<FxHashMap<PathBuf, StoreFile>>> = OnceLock::new();
    MEMO.get_or_init(Shards::new)
}

/// What the file memo keeps of a store file's [`Input`]: all but its path,
/// which is the memo's key.
#[derive(Clone, Copy)]
struct StoreFile {
    digest: Sha256Digest,
    size: u64,
    executable: u32,
    mode: u32,
}

fn memoized_file(path: &Path) -> Option<Input> {
    let file = *file_memo()
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)?;
    Some(Input {
        path: path.to_path_buf(),
        digest: file.digest,
        size: file.size,
        executable: file.executable,
        mode: file.mode,
    })
}

/// The lock that [`read_input`] holds while it reads the store file `path`
/// for the file memo (single flight). Sharded across 64 buckets so concurrent
/// workers reading distinct cold files never contend on one global map.
fn store_file_flight(path: &Path) -> FileFlight {
    type FlightShard = Mutex<FxHashMap<PathBuf, std::sync::Weak<Mutex<()>>>>;
    static FLIGHTS: OnceLock<Box<[FlightShard]>> = OnceLock::new();
    let shards = FLIGHTS.get_or_init(|| {
        (0..SHARDS)
            .map(|_| Mutex::new(FxHashMap::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    let bytes = path.as_os_str().as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in &bytes[bytes.len().saturating_sub(64)..] {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mut flights = shards[(hash % SHARDS as u64) as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(flight) = flights.get(path).and_then(std::sync::Weak::upgrade) {
        return flight;
    }
    if flights.len() >= 64 {
        flights.retain(|_, flight| flight.strong_count() > 0);
    }
    let flight = Arc::new(Mutex::new(()));
    flights.insert(path.to_path_buf(), Arc::downgrade(&flight));
    flight
}

type FileFlight = Arc<Mutex<()>>;

fn remember_file(input: &Input) {
    let mut memo = file_memo()
        .of(&input.path)
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if memo.len() >= FILE_MEMO_LIMIT / SHARDS {
        memo.clear();
    }
    memo.insert(
        input.path.clone(),
        StoreFile {
            digest: input.digest,
            size: input.size,
            executable: input.executable,
            mode: input.mode,
        },
    );
}

/// Whether `path` is a file of a published repository tree below the
/// canonical cache root (`<store>/<identity>/...` of a repository tree store,
/// [`REPOSITORY_TREE_STORES`]: content-addressed, verified when materialized
/// before execution, and only ever replaced as a whole by a tree of the same
/// content) or a blob of the content-addressed store (`cas/<digest>-<mode>`,
/// read-only and immutable), spelled exactly as its normal components.
/// Published outputs are not: their producer can publish them again in this
/// process. Neither are the stores' temporary entries (`.stage-*`,
/// `.trash-*`, `.tmp-*`) nor the rest of `repositories/`.
fn store_file(root: Option<&Path>, path: &Path) -> bool {
    let Some(root) = root else {
        return false;
    };
    let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
    if !plain(root_bytes) {
        return store_file_by_components(root, path);
    }
    // Spelled as its components: plain as well.
    plain(bytes)
        && plain_rest(root_bytes, bytes)
            .is_some_and(|rest| !has_parent_name(rest) && in_store(rest))
}

/// Whether the names below the cache root (`/`-separated, normal) are a
/// store file's ([`store_file`]).
fn in_store(rest: &[u8]) -> bool {
    match rest.strip_prefix(b"cas/") {
        Some(blob) => !blob.contains(&b'/') && !blob.starts_with(b"."),
        None => repository_tree_rest(rest).is_some_and(|below| !below.is_empty()),
    }
}

/// [`store_file`] below a `root` that is not [`plain`], by components.
fn store_file_by_components(root: &Path, path: &Path) -> bool {
    relative_names(path, root).is_some_and(|names| in_store(&names))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

/// Whether `path` is a file of a published repository tree below the
/// canonical cache root (a [`store_file`] that is no `cas/` blob), spelled
/// exactly as its normal components.
fn repository_tree_file(root: &Path, path: &Path) -> bool {
    let tree_file = |rest: &[u8]| repository_tree_rest(rest).is_some_and(|below| !below.is_empty());
    let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
    if !plain(root_bytes) {
        return relative_names(path, root).is_some_and(|names| tree_file(&names))
            && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str();
    }
    plain(bytes)
        && plain_rest(root_bytes, bytes)
            .is_some_and(|rest| !has_parent_name(rest) && tree_file(rest))
}

/// Digest and mode of a regular file; `root` (the canonical cache root)
/// enables following published symlink outputs when `follow` is set. A file
/// of the cache's immutable stores is read once per process ([`file_memo`]).
fn read_input(path: &Path, root: Option<&Path>, follow: bool) -> Result<Input, String> {
    if let Some(input) = remote_only_input(path) {
        return Ok(input);
    }
    let (path, leaf) = if follow {
        resolve_published(path, root)?
    } else {
        (path.to_path_buf(), None)
    };
    let stored = store_file(root, &path);
    if stored && let Some(input) = memoized_file(&path) {
        return Ok(input);
    }
    // One reader per store file at a time: the actions that start together
    // read the same files (a toolchain, a package's sources), and every
    // other reader takes the first one's result from the memo.
    let flight = stored.then(|| store_file_flight(&path));
    let _reading = flight
        .as_ref()
        .map(|flight| flight.lock().unwrap_or_else(|e| e.into_inner()));
    if stored && let Some(input) = memoized_file(&path) {
        return Ok(input);
    }
    #[cfg(test)]
    FILE_READS.with(|reads| reads.set(reads.get() + 1));
    let metadata = regular_file_known(&path, root, leaf)?;
    let input = read_regular_from(&path, metadata, owned_by(root, &path), false)?;
    if stored {
        remember_file(&input);
    }
    Ok(input)
}

/// A remote-only published output (crate::remote_outputs) as an input:
/// its digest and size, published mode, never read.
fn remote_only_input(path: &Path) -> Option<Input> {
    let file = crate::remote_outputs::get(path)?;
    Some(Input {
        path: path.to_path_buf(),
        digest: Sha256Digest::from_hex(&file.hash)?,
        size: file.size,
        executable: 0o111,
        mode: OUTPUT_MODE,
    })
}

/// Materialize the remote-only output published at `path`
/// (RemoteActionInputFetcher before a local consumer runs): its blob is
/// downloaded (verified) into the store and linked at its published path,
/// where it then is an ordinary published output. A blob the remote CAS
/// lost invalidates its producer's cache entry and fails the consumer
/// with Bazel's lost-input text; the command is retried
/// (`--experimental_remote_cache_eviction_retries`).
fn materialize(cas: &Path, root: &Path, path: &Path) -> Result<(), String> {
    if crate::remote_outputs::get(path).is_none() {
        return Ok(());
    }
    static STRIPES: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    let stripe = usize::try_from(crate::digest_memo::path_hash(path)).unwrap_or(0) % 64;
    let _single = STRIPES[stripe].lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = crate::remote_outputs::get(path) else {
        return Ok(());
    };
    let exec = action_entry(root, path).and_then(|entry| {
        path.strip_prefix(entry.join("outputs"))
            .ok()
            .map(Path::to_path_buf)
    });
    if fs::symlink_metadata(path).is_ok() {
        crate::remote_outputs::materialized(path, None);
        return Ok(());
    }
    let shown = exec.as_deref().unwrap_or(path).display().to_string();
    let remote = crate::remote_cache::active().ok_or_else(|| {
        format!("remote-only output {shown} needs the remote cache, which is not configured")
    })?;
    let digest = crate::reapi::Digest {
        hash: file.hash.clone(),
        size: file.size,
    };
    let bytes = match remote.fetch_blob(&digest) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            // ActionRewindStrategy's lost inputs: the producer reruns on
            // the next attempt.
            lost_remote_output(path);
            return Err(format!(
                "Lost inputs no longer available remotely: {shown} ({digest})"
            ));
        }
        Err(error) => {
            crate::remote_cache::note_remote_failure();
            return Err(format!("Failed to fetch remote input {shown}: {error}"));
        }
    };
    let blob = store_bytes(cas, &bytes, 0o111)?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid output path {}", path.display()))?;
    ensure_directory(parent)?;
    let replacement = temporary(parent, "remote");
    if hard_link(&blob, &replacement).is_err() {
        // The blob vanished since it was stored (a concurrent collection
        // removes unlinked blobs): stored once more.
        let blob = if fs::symlink_metadata(&blob).is_err() {
            store_bytes(cas, &bytes, 0o111)?
        } else {
            blob
        };
        if hard_link(&blob, &replacement).is_err() {
            copy_verified(&blob, &replacement, digest_of_hex(&file.hash)?)?;
            set_mode(&replacement, OUTPUT_MODE)?;
        }
    }
    fs::rename(&replacement, path).map_err(|e| io_error("cannot publish", path, e))?;
    crate::remote_outputs::materialized(path, exec.as_deref());
    Ok(())
}

/// The remote-only output published at `path` is gone from the remote CAS:
/// its producer's cache entry is invalidated (the producer reruns on the
/// next attempt) and the command is marked for a retry.
pub(crate) fn lost_remote_output(path: &Path) {
    let hash = crate::remote_outputs::get(path).map(|file| file.hash);
    crate::remote_outputs::note_lost(hash.as_deref().unwrap_or(""));
    let entry = crate::remote_outputs::entry_of(path).map(Path::to_path_buf);
    if let Some(entry) = entry {
        let _ = fs::remove_file(entry.join("manifest.json"));
        forget_outputs(&entry);
        forget_published(&entry);
        crate::remote_outputs::forget_entry(&entry);
    }
}

fn digest_of_hex(text: &str) -> Result<Sha256Digest, String> {
    Sha256Digest::from_hex(text).ok_or_else(|| format!("invalid digest '{text}'"))
}

/// read_input for a path already checked to be a regular file.
#[cfg(test)]
fn read_regular(path: &Path, owned: bool, publishing: bool) -> Result<Input, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))?;
    read_regular_from(path, metadata, owned, publishing)
}

/// [`read_regular`] with `metadata`, the caller's lstat of `path` (taken
/// just before).
fn read_regular_from(
    path: &Path,
    metadata: fs::Metadata,
    owned: bool,
    publishing: bool,
) -> Result<Input, String> {
    read_regular_state(path, metadata, owned, publishing).map(|(input, _)| input)
}

/// [`read_regular_from`], with the state the file was read in (for an
/// output being published: [`ensure_blob_hashed`]).
fn read_regular_state(
    path: &Path,
    metadata: fs::Metadata,
    owned: bool,
    publishing: bool,
) -> Result<(Input, FileKey), String> {
    let (digest, metadata) = hash_file_from(path, metadata, owned, publishing)?;
    if !metadata.is_file() {
        return Err(format!("expected regular file: '{}'", path.display()));
    }
    let input = Input {
        path: path.to_path_buf(),
        digest,
        size: metadata.size(),
        executable: metadata.permissions().mode() & 0o111,
        mode: metadata.permissions().mode() & 0o7777,
    };
    Ok((input, file_key(&metadata, owned)))
}

/// Inputs (or tree files) per helper thread of [`try_map_ordered`]: fewer
/// items are mapped on the calling thread.
const PARALLEL_ITEMS_PER_THREAD: usize = 32;
/// At most this many threads map one set of items ([`try_map_ordered`]).
const PARALLEL_THREADS: usize = 16;

/// The helper threads that all [`try_map_ordered`] calls of the process
/// share. Concurrent actions (up to `--jobs`) and nested reads (a tree input
/// read on another call's helper) take helpers from this one budget instead
/// of starting up to PARALLEL_THREADS each, which could add up to hundreds of
/// threads: enough to exhaust a pids cgroup, and an action whose spawn then
/// fails with EAGAIN fails (`retry_spawn` retries only ETXTBSY). A call that
/// finds the budget exhausted maps on its calling thread; nothing waits for
/// a helper.
struct HelperBudget {
    available: std::sync::atomic::AtomicUsize,
}

impl HelperBudget {
    const fn new(capacity: usize) -> Self {
        Self {
            available: std::sync::atomic::AtomicUsize::new(capacity),
        }
    }

    /// Up to `wanted` helpers, as many as are free now (possibly none).
    fn take(&self, wanted: usize) -> usize {
        let mut available = self.available.load(Ordering::Relaxed);
        loop {
            let granted = available.min(wanted);
            if granted == 0 {
                return 0;
            }
            match self.available.compare_exchange_weak(
                available,
                available - granted,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return granted,
                Err(current) => available = current,
            }
        }
    }

    fn give_back(&self, count: usize) {
        self.available.fetch_add(count, Ordering::AcqRel);
    }
}

/// Helpers a call took from its budget and has not given back: each one is
/// returned once its thread was joined (or could not be started), the rest
/// when this is dropped, which [`try_map_ordered_in`] does only after its
/// thread scope joined every helper, also when unwinding. So the threads
/// alive at any moment never outnumber the budget.
struct TakenHelpers<'a> {
    budget: &'a HelperBudget,
    count: std::cell::Cell<usize>,
}

impl TakenHelpers<'_> {
    fn give_back(&self, count: usize) {
        let count = count.min(self.count.get());
        self.count.set(self.count.get() - count);
        self.budget.give_back(count);
    }
}

impl Drop for TakenHelpers<'_> {
    fn drop(&mut self) {
        self.budget.give_back(self.count.get());
    }
}

/// The process-wide helper budget: as many helpers as the process has
/// available cores.
fn helper_budget() -> &'static HelperBudget {
    static BUDGET: OnceLock<HelperBudget> = OnceLock::new();
    BUDGET.get_or_init(|| HelperBudget::new(available_cores()))
}

fn available_cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from))
}

/// `map` over `items`, results in `items` order. Callers consume them in
/// order and stop at the first error, which is therefore exactly the error a
/// sequential pass reports. Up to PARALLEL_ITEMS_PER_THREAD items run on the
/// calling thread, also stopping at the first error; more run on up to
/// PARALLEL_THREADS threads (the calling thread included, helpers taken from
/// the process-wide [`HelperBudget`]), where items after an error are mapped
/// too and their results discarded. Reading many inputs (an SDK, a large
/// tree) is then bounded by the I/O and hashing throughput of several cores
/// instead of one.
pub(crate) fn try_map_ordered<T, R>(
    items: &[T],
    map: impl Fn(&T) -> Result<R, String> + Sync,
) -> Vec<Result<R, String>>
where
    T: Sync,
    R: Send,
{
    try_map_ordered_in(helper_budget(), items, map)
}

/// [`try_map_ordered`] that maps every item, also after a failure.
fn try_map_all<T, R>(
    items: &[T],
    map: impl Fn(&T) -> Result<R, String> + Sync,
) -> Vec<Result<R, String>>
where
    T: Sync,
    R: Send,
{
    try_map_in(helper_budget(), items, map, false)
}

/// [`try_map_ordered`] with helpers from `budget`.
fn try_map_ordered_in<T, R>(
    budget: &HelperBudget,
    items: &[T],
    map: impl Fn(&T) -> Result<R, String> + Sync,
) -> Vec<Result<R, String>>
where
    T: Sync,
    R: Send,
{
    try_map_in(budget, items, map, true)
}

/// [`try_map_ordered_in`]; `stop` at the first failure when mapping on the
/// calling thread alone (otherwise every item is mapped).
fn try_map_in<T, R>(
    budget: &HelperBudget,
    items: &[T],
    map: impl Fn(&T) -> Result<R, String> + Sync,
    stop: bool,
) -> Vec<Result<R, String>>
where
    T: Sync,
    R: Send,
{
    let wanted = (items.len() / PARALLEL_ITEMS_PER_THREAD)
        .min(PARALLEL_THREADS)
        .min(available_cores())
        .saturating_sub(1);
    let taken = TakenHelpers {
        budget,
        count: std::cell::Cell::new(if wanted == 0 { 0 } else { budget.take(wanted) }),
    };
    if taken.count.get() == 0 {
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            let result = map(item);
            let failed = result.is_err();
            results.push(result);
            if failed && stop {
                break;
            }
        }
        return results;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else {
                return done;
            };
            done.push((index, map(item)));
        }
    };
    let mut slots: Vec<Option<Result<R, String>>> = (0..items.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        // A helper that cannot be started leaves its share to the others.
        let helpers: Vec<_> = (0..taken.count.get())
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        taken.give_back(taken.count.get() - helpers.len());
        let mut done = work();
        for helper in helpers {
            let joined = helper.join();
            taken.give_back(1);
            match joined {
                Ok(more) => done.extend(more),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        for (index, result) in done {
            slots[index] = Some(result);
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.expect("every item is mapped"))
        .collect()
}

/// A regular file [`read_tree`] found; it is read after the walk.
struct WalkedFile {
    /// Its path relative to the tree root.
    child: PathBuf,
    /// Where it is read: its own path, or the canonical path of the file a
    /// symlink led to.
    path: PathBuf,
    /// Its lstat, when nothing changed the file since (no chmod).
    metadata: Option<fs::Metadata>,
    owned: bool,
    /// An output tree's own normalized file: an output being published,
    /// hashed without being remembered by its path ([`hash_file_from`]).
    publishing: bool,
}

fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Whether a link at `child` (relative to a tree root) with the relative
/// `target` names a path outside the tree, lexically.
fn leaves_tree(child: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = child
        .parent()
        .map_or(0, |parent| parent.components().count());
    for component in target.components() {
        match component {
            Component::ParentDir if depth == 0 => return true,
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            _ => {}
        }
    }
    false
}

/// Walk a tree, the names of each directory in byte order. `mode` decides
/// about symlinks ([`TreeRead`]): a published tree has none (an explicit
/// error); anywhere else a symlink is followed as TreeArtifactValue.visitTree
/// (skyframe/TreeArtifactValue.java:548-592) follows it: a link to a file is
/// that file at the link's path, a link to a directory is walked at the
/// link's path; a dangling link (`child X is a dangling symbolic link`), a
/// link to anything else and a special file (`child X has an unsupported
/// type`) and a link that cannot be resolved (ELOOP) fail. A directory that
/// a link leads back into one of the directories it lies in is reported as
/// ELOOP at once (genuine recurses through the cycle until the kernel's
/// limit of 40 links per lookup stops it). An output tree's entries that no
/// link led to are made OUTPUT_MODE before they are read (completed tree
/// outputs, ActionOutputMetadataStore.java:263-282); such files are outputs
/// being published (see [`hash_file_from`]); a file a link led to is read
/// where it lies, like any input. The files are read after the walk
/// ([`try_map_ordered`]); the first failure in walk order is reported,
/// exactly as if each file were read when the walk reached it.
fn read_tree(root: &Path, cache: Option<&Path>, mode: TreeRead<'_>) -> Result<Tree, String> {
    read_walked(walk_tree(root, cache, mode)?).map(|(tree, _)| tree)
}

/// A walked tree ([`walk_tree`]), whose files [`read_walked`] reads.
struct WalkedTree {
    directories: BTreeSet<PathBuf>,
    links: BTreeSet<PathBuf>,
    files: Vec<WalkedFile>,
    /// The walk's failure, reported after the files found before it.
    failure: Option<String>,
}

/// [`read_tree`]'s files, in walk order, then its walk failure; with the
/// state each output being published was read in (its normalized files:
/// [`ensure_blob_hashed`]), by its name.
fn read_walked(walked: WalkedTree) -> Result<(Tree, BTreeMap<PathBuf, FileKey>), String> {
    let inputs = try_map_ordered(&walked.files, |file| {
        let metadata = match &file.metadata {
            Some(metadata) => metadata.clone(),
            None => fs::symlink_metadata(&file.path)
                .map_err(|e| io_error("cannot inspect", &file.path, e))?,
        };
        read_regular_state(&file.path, metadata, file.owned, file.publishing)
    });
    let mut tree = Tree {
        files: BTreeMap::new(),
        directories: walked.directories,
        links: walked.links,
    };
    let mut states = BTreeMap::new();
    for (file, read) in walked.files.into_iter().zip(inputs) {
        let (input, state) = read?;
        if file.publishing {
            states.insert(file.child.clone(), state);
        }
        tree.files.insert(file.child, input);
    }
    match walked.failure {
        Some(failure) => Err(failure),
        None => Ok((tree, states)),
    }
}

/// [`read_tree`]'s walk: the directories, links and files to read (an
/// output tree's entries are normalized here), or the root's failure.
fn walk_tree(root: &Path, cache: Option<&Path>, mode: TreeRead<'_>) -> Result<WalkedTree, String> {
    #[cfg(test)]
    TREE_WALKS.with(|walks| walks.set(walks.get() + 1));
    let root_metadata = real_directory(root, cache)?;
    let owned = owned_by(cache, root);
    let normalize = matches!(mode, TreeRead::Output(_));
    // An output tree's directories that no link led to, before each is
    // listed: those the action left without an owner permission get it
    // (B112). Genuine makes each entry OUTPUT_MODE before it lists a
    // directory (TreeArtifactValue.Visitor.visit, the visitor's
    // setPathPermissions), so a read-only or unreadable directory is
    // walked and published; natively the directories stay writable until
    // publication seals them ([`publish_tree`]: its root must move into the
    // cache, its files may be replaced by store inodes, a hardlinked file
    // gets an inode of its own here, [`unshare_output`]).
    let accessible = |path: &Path, metadata: &fs::Metadata| -> Result<(), String> {
        if normalize {
            owner_writable_if_needed(path, metadata)
                .map_err(|e| io_error("cannot set permissions", path, e))?;
        }
        Ok(())
    };
    accessible(root, &root_metadata)?;
    // A validation failure names the tree like Bazel's
    // reportOutputTreeArtifactErrors (SkyframeActionExecutor.java:1554-1567).
    let invalid = |message: String| match mode {
        TreeRead::Output(output) => format!(
            "error while validating output tree artifact {}: {message}",
            output.pretty
        ),
        _ => format!("tree '{}': {message}", root.display()),
    };
    let too_many_links = |path: &Path| {
        invalid(format!(
            "{} (Too many levels of symbolic links)",
            path.display()
        ))
    };
    // What the symlink at `path` (`child` below the root) resolves to.
    let follow = |path: &Path, child: &Path| -> Result<fs::Metadata, String> {
        let dangling = |hint: String| {
            invalid(format!(
                "child {} is a dangling symbolic link{hint}",
                child.display()
            ))
        };
        let target = match mode {
            TreeRead::Output(_) => {
                Some(fs::read_link(path).map_err(|e| io_error("cannot read link", path, e))?)
            }
            _ => None,
        };
        if let (TreeRead::Output(output), Some(target)) = (mode, &target)
            && target.is_absolute()
            && target.starts_with(output.work)
            && !output
                .execroot
                .is_some_and(|execroot| target.starts_with(execroot))
        {
            return Err(dangling(
                "; its absolute target lies in the action's sandbox or temporary directory, which are gone once the action has run"
                    .to_owned(),
            ));
        }
        match fs::metadata(path) {
            Ok(metadata) => Ok(metadata),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) =>
            {
                Err(dangling(match &target {
                    Some(target) if leaves_tree(child, target) => format!(
                        "; its target '{}' lies outside the tree, and a native execution root holds only the action's inputs and outputs",
                        target.display()
                    ),
                    _ => String::new(),
                }))
            }
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
                Err(too_many_links(path))
            }
            Err(e) => Err(io_error("cannot inspect", path, e)),
        }
    };
    let mut directories = BTreeSet::new();
    let mut links = BTreeSet::new();
    let mut files: Vec<WalkedFile> = Vec::new();
    let mut walk = || -> Result<(), String> {
        // Directories to list: the relative path, whether a link led there,
        // and the identities of the directories it lies in (itself
        // included).
        let mut pending = vec![(PathBuf::new(), false, vec![identity(&root_metadata)])];
        while let Some((relative, linked, ancestors)) = pending.pop() {
            let directory = root.join(&relative);
            let mut entries = fs::read_dir(&directory)
                .map_err(|e| io_error("cannot list directory", &directory, e))?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| io_error("cannot list directory", &directory, e))?;
            entries.sort();
            for name in entries {
                let child = relative.join(&name);
                let path = root.join(&child);
                let metadata = fs::symlink_metadata(&path)
                    .map_err(|e| io_error("cannot inspect", &path, e))?;
                let (metadata, linked) = if !metadata.file_type().is_symlink() {
                    (metadata, linked)
                } else if matches!(mode, TreeRead::Published) {
                    return Err(format!(
                        "published tree artifact entry '{}' is a symlink",
                        path.display()
                    ));
                } else {
                    let resolved = follow(&path, &child)?;
                    links.insert(child.clone());
                    (resolved, true)
                };
                if metadata.is_dir() {
                    let directory = identity(&metadata);
                    if ancestors.contains(&directory) {
                        return Err(too_many_links(&path));
                    }
                    if !linked {
                        accessible(&path, &metadata)?;
                    }
                    let mut inner = ancestors.clone();
                    inner.push(directory);
                    directories.insert(child.clone());
                    pending.push((child, linked, inner));
                } else if metadata.is_file() && linked {
                    // Read where the links lead, never chmod'ed: it can lie
                    // outside the tree (`chmod && !traversedSymlink`).
                    let target = fs::canonicalize(&path)
                        .map_err(|e| io_error("cannot resolve", &path, e))?;
                    files.push(WalkedFile {
                        child,
                        owned: owned_by(cache, &target),
                        path: target,
                        metadata: None,
                        publishing: false,
                    });
                } else if metadata.is_file() {
                    if normalize {
                        unshare_output(&path, &metadata)?;
                        set_mode(&path, OUTPUT_MODE)?;
                    }
                    files.push(WalkedFile {
                        child,
                        path,
                        metadata: (!normalize).then_some(metadata),
                        owned,
                        publishing: normalize,
                    });
                } else {
                    return Err(invalid(format!(
                        "child {} has an unsupported type",
                        child.display()
                    )));
                }
            }
        }
        Ok(())
    };
    let failure = walk().err();
    Ok(WalkedTree {
        directories,
        links,
        files,
        failure,
    })
}

/// Published tree artifacts by path ([`published_output`]), read once per
/// process and shared by every consumer, like Bazel's in-memory
/// TreeArtifactValue instead of a walk of the tree per consuming action. A
/// published tree is read-only by contract (TREE_ROOT_MODE and OUTPUT_MODE,
/// checked by [`tree_valid`]). Its producer seeds the entry when its cache
/// entry is valid or when it publishes the tree, and drops it before it
/// removes a stale entry, so a tree published again in this process
/// replaces the old value.
struct TreeMemo {
    trees: Shards<FxHashMap<PathBuf, Arc<Tree>>>,
    /// Memoized tree paths indexed by action entry (`<root>/actions/<key>`),
    /// so [`forget_trees`] on an action entry is O(1) in a single shard.
    entries: Shards<FxHashMap<PathBuf, Vec<PathBuf>>>,
    /// Files plus directories of all memoized trees (TREE_MEMO_LIMIT).
    total: AtomicUsize,
}

fn tree_memo() -> &'static TreeMemo {
    static MEMO: OnceLock<TreeMemo> = OnceLock::new();
    MEMO.get_or_init(|| TreeMemo {
        trees: Shards::new(),
        entries: Shards::new(),
        total: AtomicUsize::new(0),
    })
}

fn tree_entries(tree: &Tree) -> usize {
    tree.files.len() + tree.directories.len()
}

fn tree_action_entry(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent()?;
    while let Some(parent) = cur.parent() {
        if cur.file_name() == Some(OsStr::new("outputs"))
            && parent.parent().and_then(Path::file_name) == Some(OsStr::new("actions"))
        {
            return Some(parent.to_path_buf());
        }
        cur = parent;
    }
    None
}

fn memoized_tree(path: &Path) -> Option<Arc<Tree>> {
    tree_memo()
        .trees
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()
}

fn remember_tree(path: PathBuf, tree: Arc<Tree>) {
    let entries = tree_entries(&tree);
    if entries > TREE_MEMO_LIMIT {
        return;
    }
    let memo = tree_memo();
    if memo.total.load(Ordering::Relaxed) + entries > TREE_MEMO_LIMIT {
        for shard in memo.trees.all() {
            shard.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        for shard in memo.entries.all() {
            shard.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        memo.total.store(0, Ordering::Relaxed);
    }
    let previous = memo
        .trees
        .of(&path)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.clone(), tree);
    if let Some(previous) = previous {
        let old = tree_entries(&previous);
        if entries >= old {
            memo.total.fetch_add(entries - old, Ordering::Relaxed);
        } else {
            memo.total.fetch_sub(old - entries, Ordering::Relaxed);
        }
    } else {
        memo.total.fetch_add(entries, Ordering::Relaxed);
        if let Some(entry) = tree_action_entry(&path) {
            memo.entries
                .of(&entry)
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .entry(entry)
                .or_default()
                .push(path);
        }
    }
}

/// Drop the memoized trees at or below `prefix`: an action's cache entry
/// that is about to be removed (and published again).
fn forget_trees(prefix: &Path) {
    let memo = tree_memo();
    if memo.total.load(Ordering::Relaxed) == 0 {
        return;
    }
    // Production path: `prefix` is `<root>/actions/<key>`, O(1) via `entries`.
    if prefix.parent().and_then(Path::file_name) == Some(OsStr::new("actions")) {
        let paths = memo
            .entries
            .of(prefix)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(prefix);
        if let Some(paths) = paths {
            let mut removed = 0;
            for path in paths {
                if let Some(tree) = memo
                    .trees
                    .of(&path)
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&path)
                {
                    removed += tree_entries(&tree);
                }
            }
            if removed > 0 {
                let _ = memo
                    .total
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        Some(cur.saturating_sub(removed))
                    });
            }
        }
        return;
    }
    // Non-action-entry prefix (tests passing a specific tree path or root):
    // scan shards for nested prefixes.
    let mut removed = 0;
    for shard in memo.trees.all() {
        let mut map = shard.write().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            continue;
        }
        map.retain(|path, tree| {
            let keep = !path.starts_with(prefix);
            if !keep {
                removed += tree_entries(tree);
            }
            keep
        });
    }
    if removed > 0 {
        let _ = memo
            .total
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(removed))
            });
    }
}

/// What a consumer reads of a published output ([`read_staged`]): a file
/// (through the published symlinks that lead to it) or an unresolved
/// symlink's link text.
#[derive(Clone)]
enum PublishedValue {
    /// The file and, when the published path is that file itself (no
    /// symlink output), its device, inode and modification time (seconds,
    /// nanoseconds) when the cache check read it.
    File(Input, Option<(u64, u64, (i64, i64))>),
    Link(PathBuf),
}

/// What the output tree links for a published output (crate::output_tree):
/// the published file itself (a hardlink of this device and inode), or a
/// symlink to its path (a tree, a symlink output).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishedKind {
    File { device: u64, inode: u64 },
    Link,
}

/// [`PublishedKind`] of `path` when this process validated it in a cache
/// check (the output and tree memos), without inspecting it again; `None`
/// when it does not know.
pub fn published_kind(path: &Path) -> Option<PublishedKind> {
    match memoized_output(path) {
        Some(PublishedValue::File(_, Some((device, inode, _)))) => {
            return Some(PublishedKind::File { device, inode });
        }
        Some(PublishedValue::File(input, None)) if input.path != path => {
            return Some(PublishedKind::Link);
        }
        Some(PublishedValue::Link(_)) => return Some(PublishedKind::Link),
        _ => {}
    }
    memoized_tree(path).map(|_| PublishedKind::Link)
}

/// Published outputs (other than trees: [`TreeMemo`]) by path, as their
/// producer's valid cache entry showed them ([`cache_valid`]), read once
/// per process and shared by every consumer like Bazel's per-build output
/// metadata, instead of being inspected again by each consuming action (a
/// TypeScript build's actions read hundreds of thousands of published
/// files and `node_modules` links). The trust is the tree memo's: a
/// published output is read-only and replaced only by its producer's
/// republication, which drops it first ([`forget_outputs`]).
struct OutputMemo {
    values: Shards<FxHashMap<PathBuf, PublishedValue>>,
    /// The memoized paths that depend on each action entry (`actions/<key>`),
    /// sharded by entry path so concurrent action hits/misses never contend.
    entries: Shards<FxHashMap<PathBuf, Vec<PathBuf>>>,
    count: AtomicUsize,
}

fn output_memo() -> &'static OutputMemo {
    static MEMO: OnceLock<OutputMemo> = OnceLock::new();
    MEMO.get_or_init(|| OutputMemo {
        values: Shards::new(),
        entries: Shards::new(),
        count: AtomicUsize::new(0),
    })
}

fn memoized_output(path: &Path) -> Option<PublishedValue> {
    output_memo()
        .values
        .of(path)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()
}

/// The action entry (`<root>/actions/<key>`) of a published path.
fn action_entry(root: &Path, path: &Path) -> Option<PathBuf> {
    action_entry_in(&root.join("actions"), path)
}

/// [`action_entry`] with `<root>/actions` already constructed.
fn action_entry_in(actions_dir: &Path, path: &Path) -> Option<PathBuf> {
    let key = path.strip_prefix(actions_dir).ok()?.components().next()?;
    Some(actions_dir.join(key))
}

/// Remember the published outputs of one valid cache entry: each path, its
/// value, and the entries it depends on.
fn remember_outputs(root: &Path, values: Vec<(PathBuf, PublishedValue)>) {
    if values.is_empty() {
        return;
    }
    let memo = output_memo();
    if memo.count.load(Ordering::Relaxed) + values.len() > OUTPUT_MEMO_LIMIT {
        for shard in memo.values.all() {
            shard.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        for shard in memo.entries.all() {
            shard.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        memo.count.store(0, Ordering::Relaxed);
    }
    let actions_dir = root.join("actions");
    let mut added = 0usize;
    for (path, value) in values {
        let first = action_entry_in(&actions_dir, &path);
        let second = match &value {
            PublishedValue::File(input, _) if input.path != path => {
                action_entry_in(&actions_dir, &input.path)
            }
            _ => None,
        };
        for entry in [first, second].into_iter().flatten() {
            memo.entries
                .of(&entry)
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .entry(entry)
                .or_default()
                .push(path.clone());
        }
        let previous = memo
            .values
            .of(&path)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, value);
        if previous.is_none() {
            added += 1;
        }
    }
    if added > 0 {
        memo.count.fetch_add(added, Ordering::Relaxed);
    }
}

/// This process is about to remove the action entry `entry` (to publish it
/// again): forget its outputs, and the symlinks that resolve into it.
fn forget_outputs(entry: &Path) {
    let memo = output_memo();
    if memo.count.load(Ordering::Relaxed) == 0 {
        return;
    }
    let paths = memo
        .entries
        .of(entry)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(entry);
    if let Some(paths) = paths {
        let mut removed = 0usize;
        for path in paths {
            if memo
                .values
                .of(&path)
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&path)
                .is_some()
            {
                removed += 1;
            }
        }
        if removed > 0 {
            let _ = memo
                .count
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(removed))
                });
        }
    }
}

/// Test hook: remember the published file `path` (below `<root>/actions/`)
/// as a cache check would, with its current device and inode.
#[cfg(test)]
pub(crate) fn remember_published_file(root: &Path, path: &Path) {
    let metadata = fs::symlink_metadata(path).unwrap();
    let input = Input {
        path: path.to_path_buf(),
        digest: Sha256Digest([0; 32]),
        size: metadata.len(),
        executable: 0o111,
        mode: OUTPUT_MODE,
    };
    let identity = Some((
        metadata.dev(),
        metadata.ino(),
        (metadata.mtime(), metadata.mtime_nsec()),
    ));
    remember_outputs(
        root,
        vec![(path.to_path_buf(), PublishedValue::File(input, identity))],
    );
}

/// Test hook: remember the published path `path` as a cache check would
/// for a symlink output or a tree (crate::output_tree links it).
#[cfg(test)]
pub(crate) fn remember_published_link(root: &Path, path: &Path) {
    remember_outputs(
        root,
        vec![(path.to_path_buf(), PublishedValue::Link(path.to_path_buf()))],
    );
}

/// Whether `path` is a published action output below the canonical cache
/// root `root`: `<root>/actions/...`, normal components only.
fn published_output(root: Option<&Path>, path: &Path) -> bool {
    let Some(root) = root else {
        return false;
    };
    let (root_bytes, bytes) = (root.as_os_str().as_bytes(), path.as_os_str().as_bytes());
    if plain(root_bytes) && plain(bytes) {
        return plain_rest(root_bytes, bytes).is_some_and(|rest| {
            let mut names = rest.split(|byte| *byte == b'/');
            names.next() == Some(b"actions") && names.all(|name| name != b"..")
        });
    }
    published_output_by_components(root, path)
}

/// [`published_output`] for paths that are not [`plain`], by components.
fn published_output_by_components(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        let mut components = relative.components();
        components.next() == Some(Component::Normal(OsStr::new("actions")))
            && components.all(|component| matches!(component, Component::Normal(_)))
    })
}

/// `tree`, read below another directory (the execution root it was
/// published from), as it was published at `root`: its files' paths below
/// `root`, with their published (blob) modes and no links
/// ([`publish_tree`]).
fn relocated(tree: Tree, root: &Path) -> Tree {
    Tree {
        files: tree
            .files
            .into_iter()
            .map(|(name, input)| {
                let path = root.join(&name);
                let mode = blob_mode(&input);
                (
                    name,
                    Input {
                        path,
                        mode,
                        ..input
                    },
                )
            })
            .collect(),
        directories: tree.directories,
        links: BTreeSet::new(),
    }
}

/// What [`read_staged`] returns for `path` when a per-process memo holds it
/// and no filesystem access is needed: a file of the immutable stores (no
/// published symlink to follow there) or a memoized published tree (a real
/// directory when it was read, and published trees stay in place).
fn memoized_staged(path: &Path, kind: InputKind, root: Option<&Path>) -> Option<Staged> {
    match kind {
        InputKind::Tree => published_output(root, path)
            .then(|| memoized_tree(path))
            .flatten()
            .map(Staged::Tree),
        InputKind::File if store_file(root, path) => memoized_file(path).map(Staged::File),
        InputKind::File => published_output(root, path)
            .then(|| memoized_output(path))
            .flatten()
            .and_then(|value| match value {
                PublishedValue::File(input, _) => Some(Staged::File(input)),
                PublishedValue::Link(_) => None,
            }),
        InputKind::SourceDirectory => memoized_source_directory(path).map(Staged::SourceDirectory),
        InputKind::Symlink => published_output(root, path)
            .then(|| memoized_output(path))
            .flatten()
            .and_then(|value| match value {
                PublishedValue::Link(text) => Some(Staged::Symlink(text)),
                PublishedValue::File(..) => None,
            }),
    }
}

/// An unresolved symlink artifact at `path` (a published symlink output):
/// its link text, read without following it
/// (FileArtifactValue.createForUnresolvedSymlink).
fn read_unresolved_symlink(path: &Path) -> Result<PathBuf, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))?;
    if !metadata.file_type().is_symlink() {
        return Err(format!(
            "unresolved symlink input '{}' is not a symlink",
            path.display()
        ));
    }
    fs::read_link(path).map_err(|e| io_error("cannot read link", path, e))
}

/// [`std::path::absolute`], without rebuilding a path that is already
/// absolute and plain (no repeated or trailing separator, no `.`
/// component), which it would return unchanged: planned inputs are.
fn absolute_input(source: &Path) -> io::Result<PathBuf> {
    let bytes = source.as_os_str().as_bytes();
    let plain = bytes.first() == Some(&b'/')
        && !bytes.ends_with(b"/")
        && !bytes.ends_with(b"/.")
        && !bytes.windows(2).any(|pair| pair == b"//")
        && !bytes.windows(3).any(|triple| triple == b"/./");
    if plain {
        Ok(source.to_path_buf())
    } else {
        std::path::absolute(source)
    }
}

/// A tree input that resolves to a published tree takes its value from the
/// tree memo (read and remembered on a miss); any other tree is read, its
/// symlinks followed ([`TreeRead::Input`]). A source directory is read once
/// per process ([`source_directory`]).
fn read_staged(path: &Path, kind: InputKind, root: Option<&Path>) -> Result<Staged, String> {
    match kind {
        InputKind::File => return Ok(Staged::File(read_input(path, root, true)?)),
        InputKind::SourceDirectory => {
            return Ok(Staged::SourceDirectory(source_directory(path, root)?));
        }
        InputKind::Symlink => return Ok(Staged::Symlink(read_unresolved_symlink(path)?)),
        InputKind::Tree => {}
    }
    let (resolved, _) = resolve_published(path, root)?;
    if !published_output(root, &resolved) {
        return Ok(Staged::Tree(Arc::new(read_tree(
            &resolved,
            root,
            TreeRead::Input,
        )?)));
    }
    if let Some(tree) = memoized_tree(&resolved) {
        return Ok(Staged::Tree(tree));
    }
    let tree = Arc::new(read_tree(&resolved, root, TreeRead::Published)?);
    remember_tree(resolved, Arc::clone(&tree));
    Ok(Staged::Tree(tree))
}

/// Artifact.prettyPrint (actions/Artifact.java:669-673) of the output at
/// `exec_path`: its root-relative path, below `bazel-out/<cfg>/<dir>`.
fn pretty_output(exec_path: &Path) -> String {
    let mut components = exec_path.components();
    let below_root = matches!(
        (components.next(), components.next(), components.next()),
        (
            Some(Component::Normal(out)),
            Some(Component::Normal(_)),
            Some(Component::Normal(_)),
        ) if out == "bazel-out"
    );
    if below_root && !components.as_path().as_os_str().is_empty() {
        components.as_path().display().to_string()
    } else {
        exec_path.display().to_string()
    }
}

/// Byte-ordered relative paths of a tree's regular files.
fn tree_listing(tree: &Tree) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = tree.files.keys().cloned().collect();
    files.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
    files
}

/// One source directory's memo slot: filled by the first reader while the
/// others wait for it (single flight); only a successful read is kept.
type SourceDirectorySlot = Arc<Mutex<Option<Arc<SourceDirectory>>>>;

/// Source directories read by this process, by path ([`source_directory`]).
/// Like Bazel's per-build artifact value of a source directory
/// (ArtifactFunction.createSourceValue, computed once per build), every
/// consumer in one command stages the value of the first read, so one build
/// never keys or stages two states of one directory. Bounded like the tree
/// memo (a memo that would exceed TREE_MEMO_LIMIT entries starts over).
#[derive(Default)]
struct SourceDirectoryMemo {
    slots: HashMap<PathBuf, SourceDirectorySlot>,
    /// Files, directories and dangling links of the filled slots.
    entries: usize,
}

fn source_directory_memo() -> &'static Mutex<SourceDirectoryMemo> {
    static MEMO: OnceLock<Mutex<SourceDirectoryMemo>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(SourceDirectoryMemo::default()))
}

fn source_directory_entries(directory: &SourceDirectory) -> usize {
    directory.files.len() + directory.directories.len() + directory.dangling.len()
}

/// The memoized value of the source directory at `path`, without waiting
/// for a read in progress.
fn memoized_source_directory(path: &Path) -> Option<Arc<SourceDirectory>> {
    let slot = source_directory_memo()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .slots
        .get(path)
        .cloned()?;
    let value = slot.try_lock().ok()?;
    value.clone()
}

/// The source directory at `path`: its memoized value, or read (once per
/// process, [`read_source_directory`]) and remembered.
fn source_directory(path: &Path, root: Option<&Path>) -> Result<Arc<SourceDirectory>, String> {
    let slot = Arc::clone(
        source_directory_memo()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .entry(path.to_path_buf())
            .or_default(),
    );
    let mut value = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(directory) = value.as_ref() {
        return Ok(Arc::clone(directory));
    }
    let directory = Arc::new(read_source_directory(path, root)?);
    *value = Some(Arc::clone(&directory));
    drop(value);
    let entries = source_directory_entries(&directory);
    let mut memo = source_directory_memo()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if memo.entries + entries > TREE_MEMO_LIMIT {
        memo.slots.retain(|_, other| Arc::ptr_eq(other, &slot));
        memo.entries = 0;
    }
    if entries <= TREE_MEMO_LIMIT {
        memo.entries += entries;
    } else {
        memo.slots.remove(path);
    }
    Ok(directory)
}

/// Walk a source directory like Bazel 9.3's source directory traversal
/// (ArtifactFunction.createSourceValue over RecursiveFilesystemTraversal
/// Function.traverseSourceChildren: one FileValue per entry, symlinks
/// followed): a symlink to a file is that file at the link's path
/// (ResolvedFileFactory.symlinkToFile, the target's metadata), a symlink to a
/// directory is walked at the link's path (symlinkToDirectory), a dangling
/// symlink is recorded with its link text (danglingSymlink), and every
/// directory is recorded (DirectoryArtifactTraversalRequest.emitEmptyDirectory
/// Nodes). A link chain that does not resolve (ELOOP) or a directory link back
/// into a directory it lies in fails (Bazel's FileSymlinkCycleException and
/// FileSymlinkInfiniteExpansionException, whose texts the planner reports
/// before execution, crate::engine); special files fail explicitly. Files
/// are read after the walk ([`try_map_ordered`]) at their own path, or a
/// linked one at its canonical path; the first failure in walk order is
/// reported.
fn read_source_directory(root: &Path, cache: Option<&Path>) -> Result<SourceDirectory, String> {
    let root_metadata = real_directory(root, cache)?;
    let owned = owned_by(cache, root);
    let mut directories = BTreeSet::new();
    let mut dangling = BTreeMap::new();
    // (relative path, where it is read, its lstat when read in place, owned)
    let mut files: Vec<(PathBuf, PathBuf, Option<fs::Metadata>, bool)> = Vec::new();
    // The directories the root lies in (itself included): a link back into
    // any of them expands without bound (FileFunction checks a link's
    // target against every ancestor of the link's path). `real_directory`
    // admitted no linked ancestor, so these are the root's real ancestors.
    let mut root_ancestors = vec![(root_metadata.dev(), root_metadata.ino())];
    for ancestor in root.ancestors().skip(1) {
        if let Ok(metadata) = fs::metadata(ancestor) {
            root_ancestors.push((metadata.dev(), metadata.ino()));
        }
    }
    let walk = || -> Result<(), String> {
        // Directories to list: the relative path, whether a link led there,
        // and the identities of the directories it lies in (itself included).
        let mut pending = vec![(PathBuf::new(), false, root_ancestors)];
        while let Some((relative, linked, ancestors)) = pending.pop() {
            let directory = root.join(&relative);
            let mut names = fs::read_dir(&directory)
                .map_err(|e| io_error("cannot list directory", &directory, e))?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| io_error("cannot list directory", &directory, e))?;
            names.sort();
            for name in names {
                let child = relative.join(&name);
                let path = root.join(&child);
                let metadata = fs::symlink_metadata(&path)
                    .map_err(|e| io_error("cannot inspect", &path, e))?;
                let through_link = linked || metadata.file_type().is_symlink();
                let metadata = if metadata.file_type().is_symlink() {
                    match fs::metadata(&path) {
                        Ok(resolved) => resolved,
                        Err(e)
                            if e.kind() == io::ErrorKind::NotFound
                                || e.raw_os_error()
                                    == Some(rustix::io::Errno::NOTDIR.raw_os_error()) =>
                        {
                            let target = fs::read_link(&path)
                                .map_err(|e| io_error("cannot read link", &path, e))?;
                            dangling.insert(child, target);
                            continue;
                        }
                        Err(e)
                            if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
                        {
                            return Err(format!(
                                "source directory entry '{}': Symlink cycle",
                                path.display()
                            ));
                        }
                        Err(e) => return Err(io_error("cannot inspect", &path, e)),
                    }
                } else {
                    metadata
                };
                if metadata.is_dir() {
                    let identity = (metadata.dev(), metadata.ino());
                    if ancestors.contains(&identity) {
                        return Err(format!(
                            "source directory entry '{}': Infinite symlink expansion",
                            path.display()
                        ));
                    }
                    let mut inner = ancestors.clone();
                    inner.push(identity);
                    directories.insert(child.clone());
                    pending.push((child, through_link, inner));
                } else if metadata.is_file() && through_link {
                    // Read where the links lead (ResolvedFile metadata of
                    // the resolved file).
                    let target = fs::canonicalize(&path)
                        .map_err(|e| io_error("cannot resolve", &path, e))?;
                    let owned = owned_by(cache, &target);
                    files.push((child, target, None, owned));
                } else if metadata.is_file() {
                    files.push((child, path, Some(metadata), owned));
                } else {
                    return Err(format!(
                        "source directory entry '{}' is not a regular file, directory or symlink; such entries are not supported by the native profile",
                        path.display()
                    ));
                }
            }
        }
        Ok(())
    };
    let walked = walk();
    let inputs = try_map_ordered(&files, |(_, path, metadata, owned)| match metadata {
        Some(metadata) => read_regular_from(path, metadata.clone(), *owned, false),
        None => fs::symlink_metadata(path)
            .map_err(|e| io_error("cannot inspect", path, e))
            .and_then(|metadata| read_regular_from(path, metadata, *owned, false)),
    });
    let mut directory = SourceDirectory {
        files: BTreeMap::new(),
        directories,
        dangling,
        root: root.to_path_buf(),
    };
    for ((child, _, _, _), input) in files.into_iter().zip(inputs) {
        directory.files.insert(child, input?);
    }
    walked?;
    Ok(directory)
}

struct PreparedAction {
    inputs: BTreeMap<PathBuf, Staged>,
    /// The spawn runs path-mapped (crate::path_mapping): its effective
    /// output paths mode is STRIP and no two of its inputs (or an input and
    /// an output) from different configurations map to one path with
    /// different contents ([`mapped_spawn`] is what executes).
    mapped: bool,
    /// Absolute input paths by destination (the first mapping of a
    /// duplicated destination): symlink outputs point at them. Only
    /// transforms ([`run_transform`] and their keys) read them: empty for
    /// a process action whose sources are all absolute ([`prepare`]).
    origins: BTreeMap<PathBuf, PathBuf>,
    outputs: Vec<PathBuf>,
    key: String,
}

fn check_one_output(action: &Action, kind: &str) -> Result<(), String> {
    if !action.command.is_empty()
        || action.program.is_some()
        || !action.arguments.is_empty()
        || !action.environment.is_empty()
        || !action.extra.param_files.is_empty()
        || action.outputs.len() != 1
    {
        return Err(format!(
            "{kind} action requires exactly one output, no program, and empty command, arguments, environment, and parameter files"
        ));
    }
    Ok(())
}

/// Validate commands and mapped input/output namespaces without filesystem I/O.
///
/// Writes require one output and no program, command, arguments, environment, or inputs.
/// Their content is arbitrary bytes, including NULs, with no argv size limit.
/// Direct runs require a nonempty, NUL-free program and an empty shell command.
/// Empty output lists are permitted for process actions. Duplicate input names
/// are permitted here; preparation checks that their contents and modes agree.
/// Transforms (symlink, template) require one output and their source among
/// the input destinations; parameter files must not overlap other paths.
/// Whether two namespace paths (distinct input destinations, outputs and
/// parameter files) are equal or one contains the other: one hashed lookup
/// per path and proper ancestor (component-wise, like `Path::starts_with`),
/// linear in the large input sets of toolchains, SDKs and node_modules trees.
///
/// Precondition: every path passed [`validate_relative`].
fn namespace_may_overlap(action: &Action) -> bool {
    // Every path passed validate_relative: relative, normal components,
    // single separators, never empty. Such paths are equal exactly when
    // their bytes are, and their proper ancestors are the prefixes that end
    // before a separator, so the lookups need neither component parsing nor
    // `Path` hashing.
    let count = action.inputs.len() + action.embedded_inputs.len();
    let mut paths: crate::fast_hash::FxHashSet<&[u8]> =
        crate::fast_hash::set_with_capacity(count + action.outputs.len());
    for destination in action
        .inputs
        .iter()
        .map(|(_, destination)| destination.as_os_str().as_bytes())
        .chain(
            action
                .embedded_inputs
                .iter()
                .map(|(destination, _)| destination.as_os_str().as_bytes()),
        )
    {
        paths.insert(destination);
    }
    let others = action
        .outputs
        .iter()
        .map(|path| path.as_os_str().as_bytes())
        .chain(
            action
                .extra
                .param_files
                .iter()
                .map(|(path, _)| path.as_os_str().as_bytes()),
        );
    for path in others {
        if !paths.insert(path) {
            return true;
        }
    }
    paths.iter().any(|path| {
        path.iter()
            .enumerate()
            .any(|(at, byte)| *byte == b'/' && paths.contains(&path[..at]))
    })
}

pub fn validate_structure(action: &Action) -> Result<(), String> {
    if let Some(java) = &action.extra.java_compile {
        java.validate(action)?;
    }
    if action.write.is_some()
        && (!action.command.is_empty()
            || action.program.is_some()
            || !action.arguments.is_empty()
            || !action.environment.is_empty()
            // Only tree inputs, which written Args expand (ParameterFileWriteAction).
            || action
                .inputs
                .iter()
                .any(|(_, name)| !action.extra.tree_inputs.contains(name.as_path()))
            || !action.extra.param_files.is_empty()
            || !action.embedded_inputs.is_empty()
            || action.extra.transform.is_some()
            || action.outputs.len() != 1)
    {
        return Err("write action requires exactly one output, no program, and empty command, arguments, environment, and inputs".into());
    }
    if action.extra.transform.is_some() && !action.embedded_inputs.is_empty() {
        return Err("only process actions have embedded inputs".into());
    }
    if action.executable_file && action.program.is_none() {
        return Err("an executable File requires a direct program".into());
    }
    if let Some(name) = action
        .extra
        .client_environment
        .keys()
        .find(|name| !action.extra.inherited_environment.contains(*name))
    {
        return Err(format!(
            "client environment value for '{name}', which is not inherited"
        ));
    }
    if (action.write.is_some() || action.extra.transform.is_some())
        && !action.extra.inherited_environment.is_empty()
    {
        return Err("only process actions inherit environment variables".into());
    }
    if action.write.is_some() && !action.extra.tree_outputs.is_empty() {
        return Err("write action output cannot be a tree artifact".into());
    }
    match &action.extra.transform {
        Some(Transform::Symlink { target, .. }) => {
            check_one_output(action, "symlink")?;
            if !action.inputs.iter().any(|(_, name)| name == target) {
                return Err("symlink action target must be an input".into());
            }
        }
        Some(Transform::Template { template, .. })
        | Some(Transform::TemplateKeyed { template, .. }) => {
            check_one_output(action, "template")?;
            if !action.inputs.iter().any(|(_, name)| name == template) {
                return Err("template action template must be an input".into());
            }
            if !action.extra.tree_outputs.is_empty() {
                return Err("template action output cannot be a tree artifact".into());
            }
        }
        Some(Transform::Unsupported { .. }) => check_one_output(action, "unsupported")?,
        Some(Transform::UnresolvedSymlink { .. }) => {
            check_one_output(action, "unresolved symlink")?;
            if !action.inputs.is_empty() || !action.extra.tree_outputs.is_empty() {
                return Err("unresolved symlink action has no inputs and a symlink output".into());
            }
            if !action.extra.symlink_outputs.contains(&action.outputs[0]) {
                return Err("unresolved symlink action output must be a symlink artifact".into());
            }
        }
        // The registration-time shape; planning rewrites it into a Template
        // (crate::engine::resolve_build_info) before plan_action validates
        // the template input.
        Some(Transform::BuildInfo { .. }) => check_one_output(action, "build info")?,
        // A planned request's placeholder; finalize replaces it.
        Some(Transform::WorkspaceStatus { .. }) => check_one_output(action, "workspace status")?,
        Some(Transform::RunfilesManifest { entries }) => {
            check_one_output(action, "runfiles manifest")?;
            check_runfiles_entries(action, entries)?;
        }
        Some(Transform::RunfilesTree {
            entries,
            manifest,
            executable,
            ..
        }) => {
            check_one_output(action, "runfiles tree")?;
            check_runfiles_entries(action, entries)?;
            if action.outputs[0].file_name() != Some(std::ffi::OsStr::new("MANIFEST"))
                || action.outputs[0]
                    .parent()
                    .is_none_or(|p| p.as_os_str().is_empty())
                || !action.extra.tree_outputs.is_empty()
            {
                return Err("runfiles tree action output must be a <dir>/MANIFEST file".into());
            }
            for path in std::iter::once(manifest).chain(executable) {
                if !action.inputs.iter().any(|(_, name)| name == path) {
                    return Err(format!(
                        "runfiles tree input '{}' is not an action input",
                        path.display()
                    ));
                }
            }
        }
        None => {}
    }
    // One hashed lookup per declared tree/directory/symlink input (an
    // action with thousands of node_modules links and package directories
    // is checked in linear time, not against every input).
    let input_names: std::cell::OnceCell<crate::fast_hash::FxHashSet<&Path>> =
        std::cell::OnceCell::new();
    let is_input = |path: &Path| {
        input_names
            .get_or_init(|| {
                action
                    .inputs
                    .iter()
                    .map(|(_, name)| name.as_path())
                    .collect()
            })
            .contains(path)
    };
    for tree in &action.extra.tree_inputs {
        if !is_input(tree) {
            return Err(format!(
                "tree input '{}' is not an action input",
                tree.display()
            ));
        }
    }
    for directory in &action.extra.source_directories {
        if !is_input(directory) || action.extra.tree_inputs.contains(directory) {
            return Err(format!(
                "source directory '{}' is not a non-tree action input",
                directory.display()
            ));
        }
    }
    for tree in &action.extra.tree_outputs {
        if !action.outputs.contains(tree) {
            return Err(format!(
                "tree output '{}' is not an action output",
                tree.display()
            ));
        }
    }
    for link in &action.extra.symlink_outputs {
        if !action.outputs.contains(link) || action.extra.tree_outputs.contains(link) {
            return Err(format!(
                "symlink output '{}' is not a non-tree action output",
                link.display()
            ));
        }
    }
    if action.write.is_some() && !action.extra.symlink_outputs.is_empty() {
        return Err("write action output cannot be a symlink artifact".into());
    }
    for link in &action.extra.symlink_inputs {
        if !is_input(link)
            || action.extra.tree_inputs.contains(link)
            || action.extra.source_directories.contains(link)
        {
            return Err(format!(
                "symlink input '{}' is not a file action input",
                link.display()
            ));
        }
    }
    if let Some(program) = &action.program {
        if program.is_empty() || program.as_bytes().contains(&0) {
            return Err("direct program must be nonempty and contain no NUL byte".into());
        }
        if !action.command.is_empty() {
            return Err("direct action requires an empty shell command".into());
        }
    }
    if action.command.as_bytes().contains(&0) {
        return Err("command contains a NUL byte".into());
    }
    for argument in &action.arguments {
        if argument.as_bytes().contains(&0) {
            return Err("argument contains a NUL byte".into());
        }
    }
    for (name, value) in action
        .environment
        .iter()
        .chain(&action.extra.execution_info)
    {
        if name.is_empty() || name.as_bytes().contains(&b'=') || name.as_bytes().contains(&0) {
            return Err("environment key must be nonempty and contain neither '=' nor NUL".into());
        }
        if value.as_bytes().contains(&0) {
            return Err("environment value contains a NUL byte".into());
        }
    }
    // Validate the complete namespace before reading inputs or invoking processes.
    for path in action
        .inputs
        .iter()
        .map(|(_, destination)| destination.as_path())
        .chain(
            action
                .embedded_inputs
                .iter()
                .map(|(destination, _)| destination.as_path()),
        )
        .chain(action.outputs.iter().map(PathBuf::as_path))
        .chain(
            action
                .extra
                .param_files
                .iter()
                .map(|(path, _)| path.as_path()),
        )
    {
        validate_relative(path)?;
    }
    if !namespace_may_overlap(action) {
        return Ok(());
    }
    // Some paths overlap: find the first one in declaration order, quadratically.
    let mut input_names: Vec<PathBuf> = Vec::new();
    for destination in action
        .inputs
        .iter()
        .map(|(_, destination)| destination.as_path())
        .chain(
            action
                .embedded_inputs
                .iter()
                .map(|(destination, _)| destination.as_path()),
        )
    {
        validate_relative(destination)?;
        if input_names
            .iter()
            .any(|p| p != destination && overlaps(p, destination))
        {
            return Err(format!(
                "overlapping input destination '{}'",
                destination.display()
            ));
        }
        input_names.push(destination.to_path_buf());
    }
    let mut outputs: Vec<PathBuf> = Vec::new();
    for output in &action.outputs {
        validate_relative(output)?;
        if input_names
            .iter()
            .chain(outputs.iter())
            .any(|p| overlaps(p, output))
        {
            return Err(format!(
                "overlapping input/output path '{}'",
                output.display()
            ));
        }
        outputs.push(output.clone());
    }
    let mut params: Vec<&PathBuf> = Vec::new();
    for (path, _) in &action.extra.param_files {
        validate_relative(path)?;
        if input_names
            .iter()
            .chain(outputs.iter())
            .chain(params.iter().copied())
            .any(|p| overlaps(p, path))
        {
            return Err(format!(
                "parameter file '{}' overlaps another action path",
                path.display()
            ));
        }
        params.push(path);
    }
    Ok(())
}

/// The namespace of a run of input destinations many actions share (the
/// Python runtime's files in every PyCompile action,
/// crate::input_segment): summarized once, so [`validate_structure_with`]
/// checks each such action's own paths against it instead of every shared
/// path again. It keeps no copy of the paths: hashes and the index of a
/// path holding each, checked against the run's own paths
/// ([`SharedPaths`]).
pub(crate) struct InputNamespace {
    /// Every destination passed [`validate_relative`], none is a proper
    /// ancestor of another (equal ones are one input, as in
    /// [`namespace_may_overlap`]), and no two different destinations (or
    /// ancestors) share a hash.
    valid: bool,
    /// The destinations by hash: the index of the first.
    paths: crate::fast_hash::FxHashMap<u64, u32>,
    /// Every proper ancestor of a destination by hash: a destination's
    /// index and the ancestor's length.
    ancestors: crate::fast_hash::FxHashMap<u64, (u32, u32)>,
}

fn path_hash(bytes: &[u8]) -> u64 {
    use std::hash::BuildHasher;
    crate::fast_hash::FxBuildHasher::default().hash_one(bytes)
}

impl InputNamespace {
    /// The index of the first destination whose bytes hash as `bytes`
    /// (the caller compares the bytes).
    pub(crate) fn first_by_hash(&self, bytes: &[u8]) -> Option<u32> {
        self.paths.get(&path_hash(bytes)).copied()
    }

    /// The summary of the run's destinations, `path(i)` for `i < count`.
    pub(crate) fn of<'a>(count: usize, path: &dyn Fn(usize) -> &'a [u8]) -> Self {
        let mut valid = u32::try_from(count).is_ok();
        let mut paths = crate::fast_hash::FxHashMap::default();
        for index in 0..count {
            let bytes = path(index);
            valid &= validate_relative(Path::new(std::ffi::OsStr::from_bytes(bytes))).is_ok();
            let known = *paths.entry(path_hash(bytes)).or_insert(index as u32);
            valid &= path(known as usize) == bytes;
        }
        let mut ancestors = crate::fast_hash::FxHashMap::default();
        if valid {
            for &index in paths.values() {
                let bytes = path(index as usize);
                for (at, byte) in bytes.iter().enumerate() {
                    if *byte == b'/' {
                        let (known, length) = *ancestors
                            .entry(path_hash(&bytes[..at]))
                            .or_insert((index, at as u32));
                        valid &= path(known as usize)[..length as usize] == bytes[..at];
                    }
                }
            }
        }
        let namespace = InputNamespace {
            valid,
            paths,
            ancestors,
        };
        // No destination is a proper ancestor of another.
        let valid = namespace.valid
            && !namespace.ancestors.iter().any(|(hash, &(index, length))| {
                namespace.paths.get(hash).is_some_and(|&known| {
                    path(known as usize) == &path(index as usize)[..length as usize]
                })
            });
        InputNamespace { valid, ..namespace }
    }
}

/// An [`InputNamespace`] with the run's paths it indexes.
pub(crate) struct SharedPaths<'a> {
    pub(crate) namespace: &'a InputNamespace,
    pub(crate) path: &'a dyn Fn(usize) -> &'a [u8],
}

impl SharedPaths<'_> {
    /// Whether `bytes` is one of the run's destinations.
    fn contains(&self, bytes: &[u8]) -> bool {
        self.namespace
            .paths
            .get(&path_hash(bytes))
            .is_some_and(|&index| (self.path)(index as usize) == bytes)
    }

    /// Whether `bytes` is a proper ancestor of one of them.
    fn contains_ancestor(&self, bytes: &[u8]) -> bool {
        self.namespace
            .ancestors
            .get(&path_hash(bytes))
            .is_some_and(|&(index, length)| {
                (self.path)(index as usize).get(..length as usize) == Some(bytes)
            })
    }
}

/// Whether `action` passes [`validate_structure`] once the inputs `shared`
/// summarizes are listed too: `action.inputs` holds the other inputs, and
/// `action.extra`'s tree, symlink and source-directory inputs are the whole
/// action's. `false` when it may not, or when the check is not decided
/// here (a write, a transform, a Java compilation): the caller lists the
/// shared inputs and validates the action itself, so every error is
/// [`validate_structure`]'s. The checks are [`validate_structure`]'s that
/// apply to a plain spawn, with the shared paths taken from the summary.
pub(crate) fn validate_structure_with(action: &Action, shared: &SharedPaths<'_>) -> bool {
    if !shared.namespace.valid
        || action.extra.java_compile.is_some()
        || action.write.is_some()
        || action.extra.transform.is_some()
    {
        return false;
    }
    if action.executable_file && action.program.is_none() {
        return false;
    }
    if action
        .extra
        .client_environment
        .keys()
        .any(|name| !action.extra.inherited_environment.contains(name))
    {
        return false;
    }
    let own: crate::fast_hash::FxHashSet<&[u8]> = action
        .inputs
        .iter()
        .map(|(_, name)| name.as_os_str().as_bytes())
        .collect();
    let is_input = |path: &Path| {
        let bytes = path.as_os_str().as_bytes();
        own.contains(bytes) || shared.contains(bytes)
    };
    if action.extra.tree_inputs.iter().any(|tree| !is_input(tree)) {
        return false;
    }
    if action
        .extra
        .source_directories
        .iter()
        .any(|directory| !is_input(directory) || action.extra.tree_inputs.contains(directory))
    {
        return false;
    }
    if action
        .extra
        .tree_outputs
        .iter()
        .any(|tree| !action.outputs.contains(tree))
    {
        return false;
    }
    if action
        .extra
        .symlink_outputs
        .iter()
        .any(|link| !action.outputs.contains(link) || action.extra.tree_outputs.contains(link))
    {
        return false;
    }
    if action.extra.symlink_inputs.iter().any(|link| {
        !is_input(link)
            || action.extra.tree_inputs.contains(link)
            || action.extra.source_directories.contains(link)
    }) {
        return false;
    }
    if let Some(program) = &action.program
        && (program.is_empty() || program.as_bytes().contains(&0) || !action.command.is_empty())
    {
        return false;
    }
    if action.command.as_bytes().contains(&0)
        || action
            .arguments
            .iter()
            .any(|argument| argument.as_bytes().contains(&0))
    {
        return false;
    }
    if action
        .environment
        .iter()
        .chain(&action.extra.execution_info)
        .any(|(name, value)| {
            name.is_empty()
                || name.as_bytes().contains(&b'=')
                || name.as_bytes().contains(&0)
                || value.as_bytes().contains(&0)
        })
    {
        return false;
    }
    let inputs = action
        .inputs
        .iter()
        .map(|(_, destination)| destination.as_path())
        .chain(
            action
                .embedded_inputs
                .iter()
                .map(|(destination, _)| destination.as_path()),
        );
    let others = action.outputs.iter().map(PathBuf::as_path).chain(
        action
            .extra
            .param_files
            .iter()
            .map(|(path, _)| path.as_path()),
    );
    if inputs
        .clone()
        .chain(others.clone())
        .any(|path| validate_relative(path).is_err())
    {
        return false;
    }
    // namespace_may_overlap over the shared paths and the action's own
    // ones: an output or parameter file equal to an earlier path, or a
    // path with a proper ancestor among them.
    let mut paths: crate::fast_hash::FxHashSet<&[u8]> =
        inputs.map(|path| path.as_os_str().as_bytes()).collect();
    for path in others {
        let bytes = path.as_os_str().as_bytes();
        if shared.contains(bytes) || !paths.insert(bytes) {
            return false;
        }
    }
    !paths.iter().any(|path| {
        shared.contains_ancestor(path)
            || path.iter().enumerate().any(|(at, byte)| {
                *byte == b'/' && (paths.contains(&path[..at]) || shared.contains(&path[..at]))
            })
    })
}

/// Runfiles entries: relative, normalized tree paths whose linked
/// destinations are action inputs.
fn check_runfiles_entries(action: &Action, entries: &RunfilesEntries) -> Result<(), String> {
    // One lookup per entry (a runfiles tree of 30,000 entries is checked in
    // linear time, not against every input).
    // `Path` equality, hashed from the bytes (crate::path_key).
    let inputs: crate::path_key::PathSet<'_> = action
        .inputs
        .iter()
        .map(|(_, name)| crate::path_key::PathKey(name.as_path()))
        .collect();
    for (path, destination) in entries.iter() {
        validate_relative(Path::new(&**path))
            .map_err(|e| format!("invalid runfiles path '{path}': {e}"))?;
        if let Some(destination) = destination
            && !inputs.contains(&crate::path_key::PathKey(destination.as_path()))
        {
            return Err(format!(
                "runfiles entry '{path}' links to '{}', which is not an action input",
                destination.display()
            ));
        }
    }
    Ok(())
}

/// The entries of a runfiles transform with the absolute path each links to.
fn frame_runfiles_entries(
    hash: &mut Sha256,
    entries: &RunfilesEntries,
    origins: &BTreeMap<PathBuf, PathBuf>,
) {
    frame_count(hash, entries.len());
    for (path, destination) in entries.iter() {
        frame(hash, path.as_bytes());
        match destination {
            Some(destination) => {
                frame(hash, b"link");
                frame(hash, origins[destination.as_path()].as_os_str().as_bytes());
            }
            None => frame(hash, b"empty"),
        }
    }
}

fn frame_input(hash: &mut Sha256, input: &Input) {
    frame(hash, &input.digest.hex_bytes());
    frame(hash, &input.executable.to_le_bytes());
}

fn frame_staged(hash: &mut Sha256, staged: &Staged) {
    match staged {
        Staged::File(input) => frame_input(hash, input),
        Staged::Tree(tree) => {
            frame(hash, b"tree");
            frame_count(hash, tree.files.len());
            for (name, input) in &tree.files {
                frame(hash, name.as_os_str().as_bytes());
                frame_input(hash, input);
            }
            frame_count(hash, tree.directories.len());
            for name in &tree.directories {
                frame(hash, name.as_os_str().as_bytes());
            }
        }
        // Everything Bazel's source directory fingerprint covers
        // (ArtifactFunction.createSourceValue: each traversed entry's path
        // and digest, empty directories and dangling links by link text),
        // plus the executable bits native staging carries.
        Staged::SourceDirectory(directory) => {
            frame(hash, b"source-directory");
            frame_count(hash, directory.files.len());
            for (name, input) in &directory.files {
                frame(hash, name.as_os_str().as_bytes());
                frame_input(hash, input);
            }
            frame_count(hash, directory.directories.len());
            for name in &directory.directories {
                frame(hash, name.as_os_str().as_bytes());
            }
            frame_count(hash, directory.dangling.len());
            for (name, target) in &directory.dangling {
                frame(hash, name.as_os_str().as_bytes());
                frame(hash, target.as_os_str().as_bytes());
            }
        }
        // UnresolvedSymlinkArtifactValue's digest is a function of the link
        // text alone.
        Staged::Symlink(text) => {
            frame(hash, b"unresolved-symlink");
            frame(hash, text.as_os_str().as_bytes());
        }
    }
}

/// Validate, read and key an action. `root` is the canonical cache root when
/// the cache exists: published symlink outputs below it are followed.
#[cfg(test)]
fn prepare(action: &Action, root: Option<&Path>) -> Result<PreparedAction, String> {
    prepare_inner(action, root, false)
}

fn prepare_inner(
    action: &Action,
    root: Option<&Path>,
    validated: bool,
) -> Result<PreparedAction, String> {
    if validated {
        debug_assert!(
            validate_structure(action).is_ok(),
            "prevalidated action '{}' failed validate_structure",
            action.id
        );
    } else {
        validate_structure(action)?;
    }
    let mut outputs = action.outputs.clone();
    outputs.sort();
    let paths_only = action
        .extra
        .transform
        .as_ref()
        .filter(|transform| transform.reads_paths_only());
    // When an action has many inputs and non-empty special-input sets (e.g.
    // rules_js actions with hundreds of symlink_inputs), index them by raw
    // path bytes for O(1) classification instead of O(log M) Path::cmp.
    let use_hash_sets = action.inputs.len() > 32;
    let tree_set: Option<FxHashSet<&[u8]>> =
        (use_hash_sets && !action.extra.tree_inputs.is_empty()).then(|| {
            action
                .extra
                .tree_inputs
                .iter()
                .map(|p| p.as_os_str().as_bytes())
                .collect()
        });
    let dir_set: Option<FxHashSet<&[u8]>> =
        (use_hash_sets && !action.extra.source_directories.is_empty()).then(|| {
            action
                .extra
                .source_directories
                .iter()
                .map(|p| p.as_os_str().as_bytes())
                .collect()
        });
    let link_set: Option<FxHashSet<&[u8]>> =
        (use_hash_sets && !action.extra.symlink_inputs.is_empty()).then(|| {
            action
                .extra
                .symlink_inputs
                .iter()
                .map(|p| p.as_os_str().as_bytes())
                .collect()
        });
    let is_tree = |destination: &Path| {
        if action.extra.tree_inputs.is_empty() {
            false
        } else if let Some(set) = &tree_set {
            set.contains(destination.as_os_str().as_bytes())
        } else {
            action.extra.tree_inputs.contains(destination)
        }
    };
    let is_dir = |destination: &Path| {
        if action.extra.source_directories.is_empty() {
            false
        } else if let Some(set) = &dir_set {
            set.contains(destination.as_os_str().as_bytes())
        } else {
            action.extra.source_directories.contains(destination)
        }
    };
    let is_link = |destination: &Path| {
        if action.extra.symlink_inputs.is_empty() {
            false
        } else if let Some(set) = &link_set {
            set.contains(destination.as_os_str().as_bytes())
        } else {
            action.extra.symlink_inputs.contains(destination)
        }
    };
    // Whether an input is read by content: runfiles transforms read only
    // their manifest and executable (the other inputs are keyed by path),
    // and the link text of unresolved symlinks, which they reproduce
    // (SourceManifestAction.writeFile, SymlinkTreeHelper
    // .createRunfilesSymlinks).
    let read = |destination: &Path| match paths_only {
        None => true,
        Some(_) if is_link(destination) => true,
        Some(Transform::RunfilesTree {
            manifest,
            executable,
            ..
        }) => manifest == destination || executable.as_deref() == Some(destination),
        Some(_) => false,
    };
    let reads: Vec<(&Path, InputKind)> = action
        .inputs
        .iter()
        .filter(|(_, destination)| read(destination))
        .map(|(source, destination)| {
            let kind = if is_tree(destination.as_path()) {
                InputKind::Tree
            } else if is_dir(destination.as_path()) {
                InputKind::SourceDirectory
            } else if is_link(destination.as_path()) {
                InputKind::Symlink
            } else {
                InputKind::File
            };
            (source.as_path(), kind)
        })
        .collect();
    // Inputs the per-process memos hold need no filesystem access; the
    // others are read up front (many of them, such as an SDK being hashed,
    // on several threads). The loop consumes the results in input order, so
    // it fails exactly where a sequential read would.
    let mut staged: Vec<Option<Result<Staged, String>>> = reads
        .iter()
        .map(|&(source, kind)| memoized_staged(source, kind, root).map(Ok))
        .collect();
    let misses: Vec<usize> = (0..staged.len())
        .filter(|&index| staged[index].is_none())
        .collect();
    // Each action reads its misses from its own starting point: the
    // actions that start together miss the same files (a toolchain, an npm
    // package's sources), and in one order they would queue behind each
    // other's single-flight reads ([`read_input`]); every miss is read
    // (no early stop), so the first failure in input order is still the one
    // reported below.
    let mut misses = misses;
    if misses.len() > PARALLEL_ITEMS_PER_THREAD {
        let offset = usize::try_from(crate::digest_memo::path_hash(Path::new(&action.id)))
            .unwrap_or(0)
            % misses.len();
        misses.rotate_left(offset);
    }
    let read_misses = try_map_all(&misses, |&index| {
        let (source, kind) = reads[index];
        read_staged(source, kind, root)
    });
    for (&index, result) in misses.iter().zip(read_misses) {
        staged[index] = Some(result);
    }
    // The first mapping of each destination (by bytes: validate_structure
    // admitted only relative normal components, so equal bytes are equal
    // paths), in input order, so that failures surface exactly where they
    // did; the ordered maps are then built from sorted runs instead of one
    // component-wise search per input (6,000-input actions).
    //
    // Only transforms read the origins (their keys and run_transform); a
    // process action keeps none. Resolving an absolute source cannot fail
    // (std::path::absolute needs the working directory only for a
    // relative one), so skipping it for such an action changes no result;
    // any relative source takes the resolving loop as before.
    let keep_origins = action.extra.transform.is_some()
        || action
            .inputs
            .iter()
            .any(|(source, _)| source.as_os_str().as_bytes().first() != Some(&b'/'));
    let mut staged = staged.into_iter();
    let mut first_origins: FxHashSet<&[u8]> =
        crate::fast_hash::set_with_capacity(if keep_origins { action.inputs.len() } else { 0 });
    let mut origin_entries: Vec<(&Path, PathBuf)> =
        Vec::with_capacity(if keep_origins { action.inputs.len() } else { 0 });
    let mut input_slots: FxHashMap<&[u8], usize> =
        HashMap::with_capacity_and_hasher(reads.len(), Default::default());
    let mut input_entries: Vec<(&Path, Staged)> = Vec::with_capacity(reads.len());
    for (source, destination) in &action.inputs {
        let name = destination.as_os_str().as_bytes();
        if keep_origins && first_origins.insert(name) {
            origin_entries.push((
                destination.as_path(),
                absolute_input(source).map_err(|e| io_error("cannot resolve input", source, e))?,
            ));
        }
        if !read(destination) {
            continue;
        }
        // Every input before the first failure has a result.
        let input = staged
            .next()
            .flatten()
            .expect("one result per read input")?;
        match input_slots.entry(name) {
            hash_map::Entry::Occupied(slot) => {
                let same = match (&input_entries[*slot.get()].1, &input) {
                    (Staged::File(a), Staged::File(b)) => {
                        a.digest == b.digest && a.executable == b.executable
                    }
                    (a, b) => a == b,
                };
                if !same {
                    return Err(format!(
                        "conflicting duplicate input destination '{}'",
                        destination.display()
                    ));
                }
            }
            hash_map::Entry::Vacant(slot) => {
                slot.insert(input_entries.len());
                input_entries.push((destination.as_path(), input));
            }
        }
    }
    let by_destination =
        |a: &Path, b: &Path| compare_relative(a.as_os_str().as_bytes(), b.as_os_str().as_bytes());
    origin_entries.sort_unstable_by(|a, b| by_destination(a.0, b.0));
    input_entries.sort_unstable_by(|a, b| by_destination(a.0, b.0));
    // Sorted and unique: collecting checks the order in one pass.
    let origins: BTreeMap<PathBuf, PathBuf> = origin_entries
        .into_iter()
        .map(|(destination, origin)| (destination.to_path_buf(), origin))
        .collect();
    let inputs: BTreeMap<PathBuf, Staged> = input_entries
        .into_iter()
        .map(|(destination, input)| (destination.to_path_buf(), input))
        .collect();
    let mut hash = Sha256::new();
    for value in [FORMAT, std::env::consts::OS, std::env::consts::ARCH] {
        frame(&mut hash, value.as_bytes());
    }
    // A constant: the executed TMPDIR (local_tmpdir) is not keyed, like
    // Bazel's rewriteLocalEnv, which runs after the action key. The
    // historical spelling is kept so existing cache entries stay valid.
    frame(&mut hash, b"TMPDIR=fresh-absolute-work-tmp");
    // Not the action's id (its owner and index, SURVEY3 S1): Bazel's action
    // key has no owner (ActionKeyComputer.getKey over computeKey, e.g.
    // SpawnAction.computeKey :396-417 — the command lines, the mnemonic, the
    // environment and the execution info), so a shared action whose owner
    // depends on the requested targets (crate::shared_actions; rules_js's
    // node_modules links) keeps its entry. Its outputs (keyed below) name
    // it: two owners registering one output path share one action or are
    // rejected at analysis (crate::engine register_output).
    frame(&mut hash, action.extra.mnemonic.as_bytes());
    match (&action.write, &action.program, &action.extra.transform) {
        (Some(write), _, _) => {
            frame(&mut hash, b"write");
            frame(&mut hash, written_content(action, write));
            frame(&mut hash, &[u8::from(write.executable)]);
        }
        (
            None,
            _,
            Some(Transform::Symlink {
                target,
                require_executable,
                ..
            }),
        ) => {
            frame(&mut hash, b"symlink");
            frame(&mut hash, target.as_os_str().as_bytes());
            frame(&mut hash, &[u8::from(*require_executable)]);
            // The published link's text is the target's absolute path: for
            // a generated target, its producer's entry. Keyed (as runfiles
            // key their links' origins), so that a producer whose key
            // changed with identical outputs (early cutoff) gives another
            // entry, never one that resolves into an older producer entry
            // this command neither checks nor marks (a collection could
            // remove that under it, docs/CACHE_GC.md). Source targets keep
            // their keys (their path is the workspace's).
            if let Some(root) = root
                && let Some(origin) = origins.get(target.as_path())
                && in_actions(root, origin)
            {
                frame(&mut hash, b"origin");
                frame(&mut hash, origin.as_os_str().as_bytes());
            }
            // The published copy carries the target's complete permission bits.
            if let Some(Staged::File(input)) = inputs.get(target) {
                frame(&mut hash, &input.mode.to_le_bytes());
            }
        }
        (
            None,
            _,
            Some(Transform::Template {
                template,
                substitutions,
                executable,
            }),
        ) => {
            frame(&mut hash, b"template");
            frame(&mut hash, template.as_os_str().as_bytes());
            frame_count(&mut hash, substitutions.len());
            for (key, value) in substitutions {
                frame(&mut hash, key);
                frame(&mut hash, value);
            }
            frame(&mut hash, &[u8::from(*executable)]);
        }
        (
            None,
            _,
            Some(Transform::TemplateKeyed {
                template,
                keyed_substitutions,
                volatile,
                callback_digest,
                ..
            }),
        ) => {
            // BuildInfoFileWriteAction.computeKey (:189-197): GUID,
            // isVolatile, the callback's bzl digest. The timestamp-bearing
            // substitutions are deliberately excluded; the template
            // input's digest enters through the ordinary input framing
            // below (and the status input's through it too for the stable
            // variant, or as constant metadata for the volatile one).
            // `keyed_substitutions` carries only the non-timestamp part of
            // the callback result (volatile SCM keys; the stable result
            // in full, which the regular status input already keys).
            frame(&mut hash, b"build-info-keyed");
            frame(&mut hash, b"7e4657a6-dd09-435e-9423-51d4846aad4a");
            frame(&mut hash, &[u8::from(*volatile)]);
            frame(&mut hash, callback_digest.as_bytes());
            frame(&mut hash, template.as_os_str().as_bytes());
            frame_count(&mut hash, keyed_substitutions.len());
            for (key, value) in keyed_substitutions {
                frame(&mut hash, key);
                frame(&mut hash, value);
            }
        }
        (None, _, Some(Transform::Unsupported { message })) => {
            frame(&mut hash, b"unsupported");
            frame(&mut hash, message.as_bytes());
        }
        (
            None,
            _,
            Some(Transform::UnresolvedSymlink {
                target,
                target_type,
                ..
            }),
        ) => {
            // UnresolvedSymlinkAction.computeKey (:92-99).
            frame(&mut hash, b"unresolved-symlink");
            frame(&mut hash, target.as_bytes());
            frame(&mut hash, target_type.name().as_bytes());
        }
        (None, _, Some(Transform::BuildInfo { volatile })) => {
            // Replaced during planning (crate::engine); keyed like the
            // resolved action would be, so a stray registration cannot
            // collide with either transform.
            frame(&mut hash, b"build-info");
            frame(&mut hash, &[u8::from(*volatile)]);
        }
        (None, _, Some(Transform::WorkspaceStatus { volatile })) => {
            // Replaced by the planned request's finalize (crate::request);
            // keyed apart so a stray placeholder cannot collide.
            frame(&mut hash, b"workspace-status-placeholder");
            frame(&mut hash, &[u8::from(*volatile)]);
        }
        (None, _, Some(Transform::RunfilesManifest { entries })) => {
            frame(&mut hash, b"runfiles-manifest");
            frame_runfiles_entries(&mut hash, entries, &origins);
        }
        (
            None,
            _,
            Some(Transform::RunfilesTree {
                entries,
                manifest,
                executable,
                create,
            }),
        ) => {
            frame(&mut hash, b"runfiles-tree");
            frame(&mut hash, &[u8::from(*create)]);
            frame_runfiles_entries(&mut hash, entries, &origins);
            frame(&mut hash, origins[manifest].as_os_str().as_bytes());
            match executable {
                Some(executable) => {
                    frame(&mut hash, b"sibling");
                    frame(&mut hash, executable.as_os_str().as_bytes());
                    frame(&mut hash, origins[executable].as_os_str().as_bytes());
                }
                None => frame(&mut hash, b"no-sibling"),
            }
        }
        (None, Some(program), None) => {
            frame(&mut hash, b"direct");
            frame(&mut hash, program.as_bytes());
            frame(&mut hash, &[u8::from(action.executable_file)]);
        }
        (None, None, None) => {
            frame(&mut hash, b"shell");
            frame(&mut hash, SHELL.as_bytes());
            frame(&mut hash, &[u8::from(action.shell_strict)]);
            let flags: &[&str] = if action.shell_strict {
                &SHELL_FLAGS
            } else {
                &["-c"]
            };
            frame(&mut hash, &(flags.len() as u64).to_le_bytes());
            for flag in flags {
                frame(&mut hash, flag.as_bytes());
            }
            frame(&mut hash, &[u8::from(action.shell_pad)]);
        }
    }
    frame(&mut hash, action.command.as_bytes());
    frame(&mut hash, &(action.arguments.len() as u64).to_le_bytes());
    for argument in &action.arguments {
        frame(&mut hash, argument.as_bytes());
    }
    frame(&mut hash, &(action.environment.len() as u64).to_le_bytes());
    for (name, value) in &action.environment {
        frame(&mut hash, name.as_bytes());
        frame(&mut hash, value.as_bytes());
    }
    frame_count(&mut hash, action.extra.inherited_environment.len());
    for name in &action.extra.inherited_environment {
        frame(&mut hash, name.as_bytes());
    }
    frame_count(&mut hash, action.extra.client_environment.len());
    for (name, value) in &action.extra.client_environment {
        frame(&mut hash, name.as_bytes());
        frame(&mut hash, value.as_bytes());
    }
    frame(&mut hash, &(inputs.len() as u64).to_le_bytes());
    for (name, input) in &inputs {
        frame(&mut hash, name.as_os_str().as_bytes());
        // Constant-metadata inputs (the volatile status and build-info
        // files) are staged but never keyed: a changed BUILD_TIMESTAMP must
        // not rebuild their consumers
        // (ActionKeyComputer/Artifact.isConstantMetadata).
        if action.extra.constant_metadata.contains(name) {
            frame(&mut hash, b"constant-metadata");
            continue;
        }
        frame_staged(&mut hash, input);
    }
    frame(&mut hash, &(outputs.len() as u64).to_le_bytes());
    for name in &outputs {
        frame(&mut hash, name.as_os_str().as_bytes());
    }
    let extra = &action.extra;
    if !extra.tree_outputs.is_empty()
        || !extra.tree_inputs.is_empty()
        || !extra.param_files.is_empty()
        || !extra.execution_info.is_empty()
        || extra.transform.is_some()
    {
        frame(&mut hash, b"n23d-extra");
        frame_count(&mut hash, extra.tree_outputs.len());
        for name in &extra.tree_outputs {
            frame(&mut hash, name.as_os_str().as_bytes());
        }
        frame_count(&mut hash, extra.tree_inputs.len());
        for name in &extra.tree_inputs {
            frame(&mut hash, name.as_os_str().as_bytes());
        }
        frame_count(&mut hash, extra.execution_info.len());
        for (name, value) in &extra.execution_info {
            frame(&mut hash, name.as_bytes());
            frame(&mut hash, value.as_bytes());
        }
        let mut params: Vec<&(PathBuf, Vec<u8>)> = extra.param_files.iter().collect();
        params.sort_by(|a, b| a.0.cmp(&b.0));
        frame_count(&mut hash, params.len());
        for (path, content) in params {
            frame(&mut hash, path.as_os_str().as_bytes());
            frame(&mut hash, content);
        }
    }
    // Only actions with source directory inputs frame this block, so every
    // other key is unchanged.
    if !extra.source_directories.is_empty() {
        // `-linked`: since sandboxed spawns see a source directory through
        // a symlink (B40), results staged before as real directories miss.
        frame(&mut hash, b"source-directories-linked");
        frame_count(&mut hash, extra.source_directories.len());
        for name in &extra.source_directories {
            frame(&mut hash, name.as_os_str().as_bytes());
        }
    }
    // Likewise only actions reading or creating unresolved symlinks.
    if !extra.symlink_inputs.is_empty() || !extra.symlink_outputs.is_empty() {
        frame(&mut hash, b"unresolved-symlinks");
        frame_count(&mut hash, extra.symlink_inputs.len());
        for name in &extra.symlink_inputs {
            frame(&mut hash, name.as_os_str().as_bytes());
        }
        frame_count(&mut hash, extra.symlink_outputs.len());
        for name in &extra.symlink_outputs {
            frame(&mut hash, name.as_os_str().as_bytes());
        }
    }
    if let Some(java) = &extra.java_compile {
        frame(&mut hash, b"java-compile-v1");
        frame(
            &mut hash,
            &postcard::to_stdvec(java).map_err(|e| e.to_string())?,
        );
    }
    // StrippingPathMapper.isPathStrippable with the inputs' metadata: a
    // spawn whose effective output paths mode is STRIP runs mapped unless
    // its inputs collide (crate::path_mapping). Only mapped spawns frame
    // this block (every other key is unchanged): the mapped command line;
    // the mapped layout is a function of the framed destinations.
    let mapped = action.write.is_none()
        && extra.transform.is_none()
        && path_mapping_effective(action)
        && strippable(
            &inputs,
            &outputs,
            extra
                .path_mapping
                .as_deref()
                .map_or(&[][..], |mapping| &mapping.additional_artifacts[..]),
        );
    if mapped {
        let mapping = extra
            .path_mapping
            .as_deref()
            .expect("an effective path mapping");
        frame(&mut hash, b"path-mapping-strip");
        frame(&mut hash, crate::path_mapping::GUID.as_bytes());
        let argv = mapped_arguments(action);
        frame_count(&mut hash, argv.len());
        for argument in &argv {
            frame(&mut hash, argument.as_bytes());
        }
        let params = mapped_param_files(action);
        frame_count(&mut hash, params.len());
        for (path, content) in &params {
            frame(&mut hash, path.as_os_str().as_bytes());
            frame(&mut hash, content);
        }
        // A native Java action's mapped compiler flags and `.jdeps`
        // unmapping (crate::java_actions; only these actions set them).
        if let Some(flags) = &mapping.java_flags {
            frame(&mut hash, b"java-flags");
            frame_count(&mut hash, flags.len());
            for flag in flags {
                frame(&mut hash, flag.as_bytes());
            }
        }
        if let Some(jdeps) = &mapping.rewrite_jdeps {
            frame(&mut hash, b"rewrite-jdeps");
            frame(&mut hash, jdeps.as_bytes());
        }
        // The additional artifacts for path mapping are no inputs, but the
        // `.jdeps` unmapping names their unmapped paths: a transitive
        // dependency that moves configuration leaves the mapped spawn's
        // bytes the same and changes the published `.jdeps` (genuine's key
        // omits them, SpawnAction.computeKey's emptySet; this key is no
        // aquery key). Framed only when present: other keys are unchanged.
        if !mapping.additional_artifacts.is_empty() {
            frame(&mut hash, b"additional-artifacts");
            frame_count(&mut hash, mapping.additional_artifacts.len());
            for artifact in &mapping.additional_artifacts {
                frame(&mut hash, artifact.as_bytes());
            }
        }
        if let Some(error) = &mapping.error {
            frame(&mut hash, b"error");
            frame(&mut hash, error.as_bytes());
        }
    }
    // A spawn that never reaches a shared cache (`local`, `no-cache`), or
    // that its own tags run unsandboxed (`no-sandbox`, `nosandbox`), runs
    // standalone in the workspace's own execution root (B103), whose path
    // its outputs may hold (`$PWD`, `realpath` of an input). The native
    // cache is shared by every worktree (genuine's action cache is per
    // output base), so such a key frames the workspace's state directory:
    // each worktree runs it once. Other keys, the REAPI key and aquery's
    // are unchanged; the strategy (`--spawn_strategy=local`) never enters a
    // key: such results are shared like genuine's disk cache shares them.
    let unsandboxed_tag =
        |key: &str| action.execution_info.contains(key) || extra.execution_info.contains_key(key);
    if action.write.is_none()
        && extra.transform.is_none()
        && (!may_be_cached(action) || unsandboxed_tag("no-sandbox") || unsandboxed_tag("nosandbox"))
        && let Some(state) = crate::worktree::state_identity()
    {
        frame(&mut hash, b"local-execroot-v1");
        frame(&mut hash, state.as_bytes());
    }
    let key = hex(&hash.finalize());
    Ok(PreparedAction {
        inputs,
        mapped,
        origins,
        outputs,
        key,
    })
}

/// The bytes a write action writes: a ParameterFileWriteAction of a
/// mapped Args writes its mapped command line (crate::path_mapping).
fn written_content<'a>(action: &'a Action, write: &'a WriteAction) -> &'a [u8] {
    action
        .extra
        .path_mapping
        .as_ref()
        .and_then(|mapping| mapping.write_content.as_deref())
        .unwrap_or(&write.content)
}

/// StrippingPathMapper.isPathStrippable over the staged inputs (by
/// destination) and the outputs: two inputs from different configurations
/// with one root-relative path must have equal contents; an output may
/// not share its root-relative path with an input (it has no metadata
/// yet).
fn strippable(
    inputs: &BTreeMap<PathBuf, Staged>,
    outputs: &[PathBuf],
    additional: &[String],
) -> bool {
    let mut seen: HashMap<&str, (&Path, Option<&Staged>)> = HashMap::new();
    // The additional artifacts for path mapping (no inputs: no metadata).
    let entries = inputs
        .iter()
        .map(|(path, staged)| (path.as_path(), Some(staged)))
        .chain(additional.iter().map(|path| (Path::new(path), None)))
        .chain(outputs.iter().map(|path| (path.as_path(), None)));
    for (path, staged) in entries {
        let Some(text) = path.to_str() else {
            continue;
        };
        let Some(key) = crate::path_mapping::collision_key(text) else {
            continue;
        };
        match seen.entry(key) {
            hash_map::Entry::Vacant(slot) => {
                slot.insert((path, staged));
            }
            hash_map::Entry::Occupied(previous) => {
                let (previous_path, previous_staged) = *previous.get();
                if previous_path == path {
                    continue;
                }
                let same = match (previous_staged, staged) {
                    (Some(Staged::File(a)), Some(Staged::File(b))) => a.digest == b.digest,
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                };
                if !same {
                    return false;
                }
            }
        }
    }
    true
}

/// The parameter files of a mapped spawn: its mapped command line's, then
/// the action's other parameter-file-like inputs (a tool's empty runfiles)
/// at their mapped paths.
fn mapped_param_files(action: &Action) -> Vec<(PathBuf, Vec<u8>)> {
    let Some(mapping) = &action.extra.path_mapping else {
        return action.extra.param_files.clone();
    };
    let mut files = mapping.param_files.clone();
    files.extend(
        action
            .extra
            .param_files
            .iter()
            .skip(mapping.replaces)
            .map(|(path, content)| {
                (
                    crate::path_mapping::strip_path(path).into_owned(),
                    content.clone(),
                )
            }),
    );
    files
}

/// The spawn a mapped action executes (crate::path_mapping; Spawn with a
/// StrippingPathMapper): the mapped program, arguments and parameter
/// files; its inputs staged at, and its outputs produced at, their mapped
/// paths (SpawnInputExpander, SandboxHelpers.getOutputs), from which they
/// are published at their own ([`execute_with_remote`]). Colliding inputs
/// have equal contents ([`strippable`]): one of them is staged.
fn mapped_spawn(
    action: &Action,
    prepared: &PreparedAction,
) -> Result<(Action, PreparedAction), String> {
    let mapping = action
        .extra
        .path_mapping
        .as_deref()
        .expect("a mapped spawn has its mapping");
    if let Some(error) = &mapping.error {
        return Err(format!("action '{}' failed: {error}", action.id));
    }
    let map = |path: &Path| crate::path_mapping::strip_path(path).into_owned();
    let map_set = |paths: &BTreeSet<PathBuf>| paths.iter().map(|path| map(path)).collect();
    let mut spawn = action.clone();
    spawn.program = mapping.program.clone().or_else(|| action.program.clone());
    if let Some(arguments) = &mapping.arguments {
        spawn.arguments = arguments.clone();
    }
    spawn.extra.param_files = mapped_param_files(action);
    let mut seen = std::collections::HashSet::new();
    spawn.inputs = action
        .inputs
        .iter()
        .map(|(source, destination)| (source.clone(), SharedPath::from(map(destination))))
        .filter(|(_, destination)| seen.insert(destination.clone()))
        .collect();
    spawn.outputs = action.outputs.iter().map(|path| map(path)).collect();
    spawn.extra.tree_outputs = map_set(&action.extra.tree_outputs);
    spawn.extra.symlink_outputs = map_set(&action.extra.symlink_outputs);
    spawn.extra.symlink_inputs = map_set(&action.extra.symlink_inputs);
    spawn.extra.tree_inputs = map_set(&action.extra.tree_inputs);
    spawn.extra.source_directories = map_set(&action.extra.source_directories);
    spawn.extra.constant_metadata = action
        .extra
        .constant_metadata
        .iter()
        .map(|path| map(path))
        .collect();
    spawn.extra.path_mapping = None;
    let mut inputs = BTreeMap::new();
    for (path, staged) in &prepared.inputs {
        inputs.entry(map(path)).or_insert_with(|| staged.clone());
    }
    let mut origins = BTreeMap::new();
    for (path, origin) in &prepared.origins {
        origins.entry(map(path)).or_insert_with(|| origin.clone());
    }
    let mut outputs: Vec<PathBuf> = prepared.outputs.iter().map(|path| map(path)).collect();
    outputs.sort();
    Ok((
        spawn,
        PreparedAction {
            inputs,
            mapped: true,
            origins,
            outputs,
            key: prepared.key.clone(),
        },
    ))
}

fn ensure_directory(path: &Path) -> Result<(), String> {
    // Below the execution root being staged: through open directories.
    if let Some(ensured) = root_dirs::ensure(path) {
        return ensured;
    }
    if ENSURED_DIRECTORIES.with(|ensured| {
        ensured
            .borrow()
            .as_ref()
            .is_some_and(|ensured| ensured.contains(path))
    }) {
        return Ok(());
    }
    let since = std::time::Instant::now();
    fs::create_dir_all(path).map_err(|e| io_error("cannot create directory", path, e))?;
    let metadata =
        fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect directory", path, e))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!("expected real directory: '{}'", path.display()));
    }
    ENSURED_DIRECTORIES.with(|ensured| {
        if let Some(ensured) = ensured.borrow_mut().as_mut() {
            ensured.insert(path.to_path_buf());
        }
    });
    sandbox_prof::add(sandbox_prof::MKDIR, since);
    Ok(())
}

thread_local! {
    /// The directories [`ensure_directory`] established during one
    /// [`stage_inputs`] call on this thread ([`EnsuredDirectories`]).
    static ENSURED_DIRECTORIES: std::cell::RefCell<Option<FxHashSet<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
    /// The repository tree directories one [`stage_inputs`] call on this
    /// thread opened ([`tree_file_metadata`]; `None`: the directory could
    /// not be opened, its files are inspected by path).
    static TREE_DIRECTORIES: std::cell::RefCell<Option<FxHashMap<PathBuf, Option<Arc<TreeDirectory>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// `lstat` of a repository tree file during staging, through its directory
/// opened once per [`stage_inputs`] call (`openat(O_PATH | O_NOFOLLOW)` of
/// the name, then `fstat`): the same metadata as `lstat(path)` — the
/// directory resolved like the path's directories are, the last component
/// not followed — without walking the path's directories for every file.
/// Every compile of a C++ target inspects thousands of one toolchain's and
/// one library's headers, before and after its process, from every job at
/// once; on an overlay filesystem those absolute-path walks of shared
/// directories serialize (36 µs per lstat of 16 jobs, 5 µs through the
/// directory). Returns the directory descriptor used, for the inspection
/// after the process ([`check_staged`]); outside staging, or when the
/// directory cannot be opened, the path is inspected as before.
fn tree_file_metadata(path: &Path) -> io::Result<(fs::Metadata, Option<Arc<TreeDirectory>>)> {
    match tree_directory(path) {
        Some(directory) => {
            let metadata = metadata_at(&directory, path)?;
            Ok((metadata, Some(directory)))
        }
        None => Ok((fs::symlink_metadata(path)?, None)),
    }
}

/// The directory of tree file `path`, opened once per staging
/// ([`tree_file_metadata`]); None outside staging or when it cannot be
/// opened.
fn tree_directory(path: &Path) -> Option<Arc<TreeDirectory>> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(_)) if !parent.as_os_str().is_empty() => {
            TREE_DIRECTORIES.with(|directories| {
                let mut directories = directories.borrow_mut();
                let directories = directories.as_mut()?;
                directories
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| {
                        let permit = crate::fd_budget::try_directory()?;
                        let fd =
                            crate::platform::open_lstat_directory(rustix::fs::CWD, parent).ok()?;
                        Some(Arc::new(TreeDirectory {
                            fd,
                            path: parent.to_path_buf(),
                            _permit: permit,
                        }))
                    })
                    .clone()
            })
        }
        _ => None,
    }
}

/// A repository tree directory open during staging ([`tree_file_metadata`]).
struct TreeDirectory {
    fd: std::os::fd::OwnedFd,
    /// The path it was opened at.
    path: PathBuf,
    _permit: crate::fd_budget::DirectoryPermit,
}

impl TreeDirectory {
    /// Whether its path still names the directory it opened (device and
    /// inode): a repository tree republished meanwhile (replaced as a
    /// whole, crate::repository_store) is another directory at that path,
    /// whose files the by-path checks inspect.
    fn current(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (rustix::fs::fstat(&self.fd), fs::metadata(&self.path)) {
            #[allow(clippy::unnecessary_cast)]
            (Ok(opened), Ok(now)) => {
                opened.st_dev as u64 == now.dev() && opened.st_ino as u64 == now.ino()
            }
            _ => false,
        }
    }
}

/// `lstat` of the file named by `path`'s last component in `directory`.
fn metadata_at(directory: &TreeDirectory, path: &Path) -> io::Result<fs::Metadata> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("a path without a file name"))?;
    fd_metadata_at(&directory.fd, name)
}

/// `lstat` of `name` (one component) in the open `directory`: the entry
/// opened as a path (`O_PATH | O_NOFOLLOW`, a symlink as itself), then
/// `fstat` (std's metadata, birth time included).
fn fd_metadata_at(directory: &std::os::fd::OwnedFd, name: &OsStr) -> io::Result<fs::Metadata> {
    let fd = crate::platform::open_entry_nofollow(directory, name)?;
    fs::File::from(fd).metadata()
}

/// `lstat` of a file of the store `cas/` (a blob or a distinct copy)
/// through the store directory, opened once per process: every job
/// inspects the blobs of the inputs it stages, and the absolute paths'
/// directories, which every job shares, serialize on an overlay
/// filesystem. Any other path, or a store directory that cannot be opened,
/// is inspected by path.
fn store_metadata(path: &Path) -> io::Result<fs::Metadata> {
    thread_local! {
        /// This thread's descriptor of the store directory it inspected last.
        static STORE: std::cell::RefCell<Option<(PathBuf, Arc<std::os::fd::OwnedFd>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return fs::symlink_metadata(path);
    };
    let directory = STORE.with(|store| {
        let mut store = store.borrow_mut();
        match store.as_ref() {
            Some((known, fd)) if known == parent => Some(Arc::clone(fd)),
            _ if parent.file_name() == Some(OsStr::new("cas")) => {
                let fd = crate::platform::open_lstat_directory(rustix::fs::CWD, parent)
                    .ok()
                    .map(Arc::new);
                if let Some(fd) = &fd {
                    *store = Some((parent.to_path_buf(), Arc::clone(fd)));
                }
                fd
            }
            _ => None,
        }
    });
    match directory {
        Some(directory) => match fd_metadata_at(&directory, name) {
            // The store directory may have been replaced since it was
            // opened (a removed cache is created again): by path, and the
            // descriptor goes.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                STORE.with(|store| *store.borrow_mut() = None);
                fs::symlink_metadata(path)
            }
            result => result,
        },
        None => fs::symlink_metadata(path),
    }
}

/// While alive, [`ensure_directory`] on this thread checks each directory
/// once: staging an execution root's inputs writes nothing but its own
/// entries, so a directory found (or made) a real directory stays one until
/// the staging ends — what the check of every later input in it would
/// find again (a C++ compile staged thousands of headers into a few
/// hundred directories: three syscalls each on an overlay filesystem whose
/// path lookups serialize across threads).
/// Entered again while active (a staging inside the spawn's preparation,
/// which keeps the set until its outputs' directories are made: nothing
/// else writes the execution root before the process starts), it changes
/// nothing; the outermost one ends it.
struct EnsuredDirectories {
    outermost: bool,
    /// The execution root staged through open directories meanwhile
    /// (root_dirs), when one was given.
    _root: Option<root_dirs::RootGuard>,
}

impl EnsuredDirectories {
    /// [`EnsuredDirectories::enter`] for staging the execution root
    /// `execroot` (an existing directory), whose entries are then made and
    /// inspected through open directories (root_dirs).
    fn enter_root(execroot: &Path) -> Self {
        let mut ensured = Self::enter();
        ensured._root = Some(root_dirs::enter(execroot));
        ensured
    }

    fn enter() -> Self {
        let outermost = ENSURED_DIRECTORIES.with(|ensured| {
            let mut ensured = ensured.borrow_mut();
            let outermost = ensured.is_none();
            if outermost {
                *ensured = Some(FxHashSet::default());
            }
            outermost
        });
        if outermost {
            TREE_DIRECTORIES.with(|opened| *opened.borrow_mut() = Some(FxHashMap::default()));
        }
        EnsuredDirectories {
            outermost,
            _root: None,
        }
    }
}

impl Drop for EnsuredDirectories {
    fn drop(&mut self) {
        if self.outermost {
            ENSURED_DIRECTORIES.with(|ensured| *ensured.borrow_mut() = None);
            TREE_DIRECTORIES.with(|opened| *opened.borrow_mut() = None);
        }
    }
}

/// Give an execution-root output file that shares its inode with another
/// file (nlink > 1) an inode of its own before publication changes its mode
/// and links it into the store: a tool may hardlink an input into its
/// output (bazel_lib's copy_to_directory hardlinks the files it copies), and
/// an input staged as a link to a repository tree file
/// ([`stage_tree_link`]) would otherwise have that tree file made 0555 and
/// hardlinked into the store — every later action staging it fails "changed
/// while it was being staged" and the store re-executes the repository
/// (its trees keep exactly one link per file, [`in_repository_store`]).
/// Genuine chmods the shared inode (OutputPermissions.READONLY) and never
/// re-checks the external file; the private copy has the same bytes.
fn unshare_output(path: &Path, metadata: &fs::Metadata) -> Result<(), String> {
    if metadata.nlink() <= 1 {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid output path {}", path.display()))?;
    let copy = temporary(parent, "unshare");
    let copied = fs::copy(path, &copy).or_else(|error| {
        // A directory the action left read-only (B112): writable for its
        // owner first (sealed with its tree, if it is one, at publication);
        // a file it left unreadable (`chmod 000`): readable for its owner
        // (genuine chmods the shared inode before reading it,
        // OutputPermissions.READONLY), never through a link.
        if error.kind() != io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        owner_writable_directory(parent)?;
        if metadata.permissions().mode() & 0o400 == 0 {
            chmod_unopenable(path, rustix::fs::FileType::RegularFile, |mode| mode | 0o400)?;
        }
        fs::copy(path, &copy)
    });
    copied.map_err(|e| io_error("cannot copy output", path, e))?;
    fs::rename(&copy, path).map_err(|e| {
        let _ = fs::remove_file(&copy);
        io_error("cannot replace output", path, e)
    })
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| io_error("cannot set permissions", path, e))
}

/// Give the directory at `path` its owner's read, write and search
/// permission where it lacks any (B112, docs/HARDLINK_STAGING.md "Read-only
/// output directories"): an action can leave a directory of its outputs
/// read-only (`chmod 555 "$1"`, `chmod -R 555`, a `cp -R` of a read-only
/// tree input), and a directory without write permission can neither move
/// to another parent (rename(2) rewrites its `..` entry) nor have entries
/// created, replaced or removed in it; one without read or search
/// permission cannot be listed or walked. Never through a link at `path`:
/// the directory is opened `O_NOFOLLOW` and changed through its descriptor;
/// one its owner cannot open (no read permission) by [`chmod_unopenable`].
/// Anything but a directory (a link, a file, nothing) is left alone.
fn owner_writable_directory(path: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, Mode, OFlags, fchmod, fstat, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let opened = crate::fd_budget::retry(|| {
        openat(CWD, path, flags, Mode::empty()).map_err(io::Error::from)
    });
    match opened {
        Ok(directory) => {
            let mode = crate::platform::stat_mode(&fstat(&directory)?);
            if mode & 0o700 != 0o700 {
                fchmod(&directory, mode_of(mode | 0o700))?;
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            chmod_unopenable(path, rustix::fs::FileType::Directory, |mode| mode | 0o700)
        }
        // A link (ELOOP), anything but a directory (ENOTDIR) or nothing.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || [rustix::io::Errno::LOOP, rustix::io::Errno::NOTDIR]
                    .iter()
                    .any(|errno| error.raw_os_error() == Some(errno.raw_os_error())) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Change the permission bits of the entry at `path` — of type `kind` (a
/// directory or a regular file), which its owner cannot open (no read
/// permission) — to `mode(current)`, never through a link at `path`
/// (review of B112: a link swapped in after an `lstat` must not get a
/// store blob's mode changed). Linux: opened `O_PATH | O_NOFOLLOW` (which
/// needs no permission on it; a link opens as the link itself), its type
/// checked with `fstat` and its mode changed through the descriptor's own
/// inode, `/proc/self/fd/N` (fchmod refuses `O_PATH` descriptors; glibc's
/// `fchmodat(AT_SYMLINK_NOFOLLOW)` does the same). Elsewhere (macOS):
/// `fchmodat(AT_SYMLINK_NOFOLLOW)` after an `lstat` found that type, which
/// changes a link swapped in meanwhile itself, never its target. Anything
/// else at `path` (or nothing) is left alone.
#[cfg(target_os = "linux")]
fn chmod_unopenable(
    path: &Path,
    kind: rustix::fs::FileType,
    mode: impl Fn(u32) -> u32,
) -> io::Result<()> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use std::os::fd::AsRawFd as _;
    let mut flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if kind == FileType::Directory {
        flags |= OFlags::DIRECTORY;
    }
    let opened = crate::fd_budget::retry(|| {
        openat(CWD, path, flags, Mode::empty()).map_err(io::Error::from)
    });
    let descriptor = match opened {
        Ok(descriptor) => descriptor,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || [rustix::io::Errno::LOOP, rustix::io::Errno::NOTDIR]
                    .iter()
                    .any(|errno| error.raw_os_error() == Some(errno.raw_os_error())) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let stat = fstat(&descriptor)?;
    if FileType::from_raw_mode(stat.st_mode) != kind {
        return Ok(());
    }
    let current = crate::platform::stat_mode(&stat) & 0o7777;
    let wanted = mode(current);
    if wanted != current {
        fs::set_permissions(
            format!("/proc/self/fd/{}", descriptor.as_raw_fd()),
            fs::Permissions::from_mode(wanted),
        )?;
    }
    Ok(())
}

/// [`chmod_unopenable`] where no `O_PATH` exists.
#[cfg(not(target_os = "linux"))]
fn chmod_unopenable(
    path: &Path,
    kind: rustix::fs::FileType,
    mode: impl Fn(u32) -> u32,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, FileType};
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if FileType::from_raw_mode(metadata.mode() as rustix::fs::RawMode) != kind {
        return Ok(());
    }
    let current = metadata.permissions().mode() & 0o7777;
    let wanted = mode(current);
    if wanted != current {
        rustix::fs::chmodat(CWD, path, mode_of(wanted), AtFlags::SYMLINK_NOFOLLOW)?;
    }
    Ok(())
}

/// Replace the file output `path`, a symlink that resolves to a regular
/// file, by a copy of that file (its content and mode; publication
/// normalizes the mode): genuine follows such a link
/// (ActionOutputMetadataStore reads the output through it); a native
/// output lives in its action's own cache entry, where the link would not
/// resolve (docs/HARDLINK_STAGING.md "Read-only output directories"). A
/// parent the action left read-only is made writable for its owner first.
fn materialize_output_link(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid output path {}", path.display()))?;
    let copy = temporary(parent, "link");
    let copied = fs::copy(path, &copy).or_else(|error| {
        if error.kind() != io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        owner_writable_directory(parent)?;
        fs::copy(path, &copy)
    });
    copied.and_then(|_| fs::rename(&copy, path)).map_err(|e| {
        let _ = fs::remove_file(&copy);
        io_error("cannot copy the file the output links to", path, e)
    })
}

/// Rename the execution-root output `source` to `target` (in the
/// completed entry: another parent). A directory the action left read-only
/// refuses it (B112): a tree's root (rename(2) rewrites its `..`) or the
/// source's parent (`chmod -R 555 $(RULEDIR)`, any output in it); on
/// `EACCES`/`EPERM` both are made writable for their owner, never through a
/// link ([`owner_writable_directory`]; the parent always lies in the
/// execution root), and the rename is tried once more. Genuine moves a
/// sandboxed spawn's outputs by rename and copies them when that fails
/// (SandboxHelpers.moveOutputs) and leaves a standalone spawn's in place.
fn rename_output(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target).or_else(|error| {
        if error.kind() != io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        owner_writable_directory(source)?;
        if let Some(parent) = source.parent() {
            owner_writable_directory(parent)?;
        }
        fs::rename(source, target)
    })
}

/// [`owner_writable_directory`] where an `lstat` of `path` gave `metadata`:
/// nothing to do for a link, a file, or a directory with every owner bit.
fn owner_writable_if_needed(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if metadata.is_dir() && metadata.permissions().mode() & 0o700 != 0o700 {
        owner_writable_directory(path)
    } else {
        Ok(())
    }
}

fn write_file(path: &Path, bytes: &[u8], executable: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_directory(parent)?;
    }
    fs::write(path, bytes).map_err(|e| io_error("cannot write", path, e))?;
    set_mode(path, 0o644 | executable)
}

/// [`write_file`] for a file that is or will be executed: an action output
/// (published 0555, OUTPUT_MODE) or an executable store blob. Written under
/// the exclusive spawn lock so no concurrently started child inherits its
/// write descriptor (crate::spawn_lock).
fn write_executable_file(path: &Path, bytes: &[u8], executable: u32) -> Result<(), String> {
    crate::spawn_lock::exclusive(true, || write_file(path, bytes, executable))
}

/// Remove a directory tree, first making read-only (0555) tree directories
/// writable again. Symlinks are never followed.
/// Removes a directory tree whose directories may be read-only.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    remove_directory(path)
}

/// Removes everything inside `path`, keeping the directory itself (a
/// persistent worker's working directory, its process's cwd).
fn clear_directory(path: &Path) -> Result<(), String> {
    let entries = fs::read_dir(path).map_err(|e| io_error("cannot read directory", path, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_error("cannot read directory", path, e))?;
        let child = entry.path();
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_directory(&child)
        } else {
            fs::remove_file(&child)
        };
        removed.map_err(|e| io_error("cannot remove", &child, e))?;
    }
    Ok(())
}

/// A persistent worker's WorkRequest inputs (WorkerSpawnRunner
/// .createWorkRequest over InputMetadataProvider.expandArtifacts): every
/// input file with its SHA-256 as lowercase hex, tree artifacts expanded to
/// their files, runfiles trees left out, a source directory listed without
/// a digest; then the parameter files. Sorted by execution path (genuine
/// lists the spawn's inputs in nested-set order: inputs, tools, parameter
/// files).
fn worker_request_inputs(
    inputs: &BTreeMap<PathBuf, Staged>,
    param_files: &[(PathBuf, Vec<u8>)],
) -> Vec<(String, String)> {
    let runfiles = |name: &Path| {
        name.components().any(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .ends_with(".runfiles")
        })
    };
    let path = |name: &Path| name.to_string_lossy().into_owned();
    let mut listed = Vec::new();
    for (name, input) in inputs {
        if runfiles(name) {
            continue;
        }
        match input {
            Staged::File(input) => listed.push((path(name), input.digest.hex())),
            Staged::Tree(tree) => {
                for (file, input) in &tree.files {
                    listed.push((path(&name.join(file)), input.digest.hex()));
                }
            }
            Staged::SourceDirectory(_) => listed.push((path(name), String::new())),
            Staged::Symlink(text) => listed.push((
                path(name),
                unresolved_symlink_digest(text.as_os_str().as_bytes()).hex(),
            )),
        }
    }
    for (name, content) in param_files {
        listed.push((path(name), digest(content).hex()));
    }
    listed
}

/// Whether `path` (an execution path) is a declared input of the spawn: a
/// staged input, a file of a tree input, or a parameter file
/// (WorkerSpawnRunner.expandArgument reads only those).
fn declared_input(
    inputs: &BTreeMap<PathBuf, Staged>,
    param_files: &[(PathBuf, Vec<u8>)],
    path: &Path,
) -> bool {
    if inputs.contains_key(path) || param_files.iter().any(|(name, _)| name == path) {
        return true;
    }
    path.ancestors()
        .skip(1)
        .any(|ancestor| match inputs.get(ancestor) {
            Some(Staged::Tree(tree)) => path
                .strip_prefix(ancestor)
                .is_ok_and(|file| tree.files.contains_key(file)),
            _ => false,
        })
}

/// Removes the directory tree at `path` (made writable first: an action may
/// leave read-only directories) holding at most one directory descriptor at
/// a time: `fs::remove_dir_all` keeps one open per level of the tree, about
/// ten for an action's work directory, for every action cleaning up at once
/// (crate::fd_budget).
fn remove_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return fs::remove_dir_all(path);
    }
    // Through open directories (P12): every entry removed relative to its
    // directory, no path walked again for each (root_dirs: on an overlay
    // filesystem the components of long paths contend across threads).
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = rustix::fs::openat(
            rustix::fs::CWD,
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            },
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
    {
        match remove_directory_at(&parent, name) {
            // (Out of descriptors: by path below.)
            Err(error) if crate::fd_budget::exhausted(&error) => {}
            result => return result,
        }
    }
    remove_directory_by_path(path)
}

/// [`remove_directory`] of the directory `name` in the open directory
/// `parent`, iteratively with at most three descriptors open below
/// `parent` (the directory being emptied, the one entered or left, and
/// the listing's own; one permit of the open-file budget: none left counts
/// as an exhausted table, and the caller removes by path): each directory
/// is made readable and writable for its owner when it is not (a sealed
/// tree), listed completely, its other entries unlinked, then entered for
/// each of its subdirectories in turn; once emptied it is left through
/// `..` and removed from there.
///
/// Every directory's identity (device, inode) is recorded when it is
/// opened, and the walk only ever works in those directories: going up,
/// `..` must be the directory the walk came down from (review of P12: a
/// directory moved out of the tree mid-walk made `..` another directory,
/// and the walk went on removing the moved directory's new siblings
/// there), and the entry it removes there must still be the directory
/// just emptied; the start must still be `name` in `parent` when it is
/// removed last. Any other state ends the walk with an error, nothing
/// outside the tree it started in removed (the caller leaves the rest to
/// the work directories' sweep or the cache's collection, never to paths
/// that something else now names). Depth costs memory for the names still
/// to visit, never stack or descriptors: a spawn can leave a chain of
/// thousands of directories. Symlinks are never followed.
fn remove_directory_at(parent: &std::os::fd::OwnedFd, name: &OsStr) -> io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, statat, unlinkat};
    let _permit = crate::fd_budget::try_directory()
        .ok_or_else(|| io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error()))?;
    /// A directory being emptied: its name in its parent, its identity
    /// when it was opened, the subdirectories still to remove.
    struct Level {
        name: OsString,
        identity: (u64, u64),
        subdirectories: Vec<OsString>,
    }
    let moved = |name: &OsStr| {
        io::Error::other(format!(
            "directory '{}' was moved while it was being removed",
            Path::new(name).display()
        ))
    };
    let identity_of = |stat: &rustix::fs::Stat| (crate::platform::stat_dev(stat), stat.st_ino);
    let (mut current, subdirectories, identity) = empty_files_at(parent, name)?;
    let mut levels = vec![Level {
        name: name.to_os_string(),
        identity,
        subdirectories,
    }];
    loop {
        let level = levels.last_mut().expect("a level being emptied");
        if let Some(subdirectory) = level.subdirectories.pop() {
            let (child, subdirectories, identity) = empty_files_at(&current, &subdirectory)?;
            current = child;
            levels.push(Level {
                name: subdirectory,
                identity,
                subdirectories,
            });
            continue;
        }
        let emptied = levels.pop().expect("a level being emptied");
        #[cfg(test)]
        REMOVAL_EMPTIED_HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(levels.len(), &emptied.name);
            }
        });
        // The directory just emptied stays open until it is removed: its
        // descriptor pins its inode, so the identity checks below compare
        // the inode recorded at its open with the same live inode (on an
        // overlay filesystem whose layers are on different filesystems,
        // without `xino`, a directory's inode number is not stable once it
        // leaves the dentry cache: closed first, a reopened lookup could
        // report another number and a spurious "moved" error leave the
        // tree behind; review of P12). Its open descriptor also pins the
        // directories above it (a cached entry holds its parent), so `..`
        // reports the number recorded on the way down. Removing an open
        // directory is fine (its descriptor then reads as empty and deleted).
        if levels.is_empty() {
            let entry = statat(parent, &emptied.name, AtFlags::SYMLINK_NOFOLLOW)?;
            if identity_of(&entry) != emptied.identity {
                return Err(moved(&emptied.name));
            }
            unlinkat(parent, &emptied.name, AtFlags::REMOVEDIR)?;
            drop(current);
            return Ok(());
        }
        let up = openat(
            &current,
            "..",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        // `..` is the directory the walk came down from, and the entry
        // there still the directory just emptied.
        let back = levels.last().expect("the level above").identity;
        if identity_of(&fstat(&up)?) != back {
            return Err(moved(&emptied.name));
        }
        let entry = statat(&up, &emptied.name, AtFlags::SYMLINK_NOFOLLOW)?;
        if identity_of(&entry) != emptied.identity {
            return Err(moved(&emptied.name));
        }
        unlinkat(&up, &emptied.name, AtFlags::REMOVEDIR)?;
        // (The emptied directory's descriptor closes here, after its removal.)
        current = up;
    }
}

/// The directory `name` in the open directory `parent` opened (made
/// readable and writable for its owner when it is not), listed completely,
/// every entry but its subdirectories unlinked: its descriptor, its
/// subdirectories' names and its identity (device, inode;
/// [`remove_directory_at`]).
fn empty_files_at(
    parent: &std::os::fd::OwnedFd,
    name: &OsStr,
) -> io::Result<(std::os::fd::OwnedFd, Vec<OsString>, (u64, u64))> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat, unlinkat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = match openat(parent, name, flags, Mode::empty()) {
        Err(rustix::io::Errno::ACCESS) => {
            let mode =
                crate::platform::stat_mode(&statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?);
            // (`chmodat` follows a link at `name`: only if one replaced the
            // directory since the open just refused, as the paths'
            // `set_permissions` did; the open below refuses a link.)
            rustix::fs::chmodat(parent, name, mode_of(mode | 0o700), AtFlags::empty())?;
            openat(parent, name, flags, Mode::empty())?
        }
        result => result?,
    };
    let stat = rustix::fs::fstat(&directory)?;
    let identity = (crate::platform::stat_dev(&stat), stat.st_ino);
    let mode = crate::platform::stat_mode(&stat);
    if mode & 0o700 != 0o700 {
        rustix::fs::fchmod(&directory, mode_of(mode | 0o700))?;
    }
    // Listed completely before anything in it is removed.
    let mut entries = Vec::new();
    for entry in rustix::fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => FileType::from_raw_mode(
                statat(&directory, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
            ),
            kind => kind,
        };
        entries.push((OsStr::from_bytes(bytes).to_os_string(), kind));
    }
    let mut subdirectories = Vec::new();
    for (entry, kind) in entries {
        if kind == FileType::Directory {
            subdirectories.push(entry);
        } else {
            unlinkat(&directory, &entry, AtFlags::empty())?;
        }
    }
    Ok((directory, subdirectories, identity))
}

/// The permission bits `bits` as rustix's mode (its raw mode is `u16` on
/// macOS, `u32` on Linux).
#[allow(clippy::unnecessary_cast)]
fn mode_of(bits: u32) -> rustix::fs::Mode {
    rustix::fs::Mode::from_raw_mode((bits & 0o7777) as rustix::fs::RawMode)
}

/// [`remove_directory`] by paths.
fn remove_directory_by_path(path: &Path) -> io::Result<()> {
    let mut pending = vec![path.to_path_buf()];
    // Every directory in visiting order: each after its parent.
    let mut directories = Vec::new();
    while let Some(directory) = pending.pop() {
        let metadata = fs::symlink_metadata(&directory)?;
        if metadata.permissions().mode() & 0o700 != 0o700 {
            fs::set_permissions(
                &directory,
                fs::Permissions::from_mode(metadata.permissions().mode() | 0o700),
            )?;
        }
        // Listed completely (its descriptor closed) before anything below
        // it is opened.
        let entries = crate::fd_budget::retry(|| fs::read_dir(&directory))?
            .collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        directories.push(directory);
    }
    for directory in directories.iter().rev() {
        fs::remove_dir(directory)?;
    }
    Ok(())
}

/// Store blob permission bits: read-only, with the keyed executable bits.
fn blob_mode(input: &Input) -> u32 {
    0o444 | input.executable
}

fn blob_path(cas: &Path, input: &Input) -> PathBuf {
    cas.join(format!("{}-{:o}", input.digest, blob_mode(input)))
}

#[cfg(test)]
thread_local! {
    /// Test hook: every hardlink attempt fails with this errno (0: none),
    /// e.g. EXDEV (cross-device) or EMLINK (link count limit).
    static FORCE_LINK_ERRNO: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// Test hook: the next staged blob is removed after ensure_blob found it
    /// valid and before it is linked (a concurrent damaged-blob removal).
    static REMOVE_BLOB_BEFORE_LINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test observation: (hardlinked, copied) staged and published files.
    static LINK_COUNTS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// Test observation: full (unmemoized) no_linked_ancestor walks.
    static FULL_ANCESTOR_WALKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Test observation: read_tree walks.
    static TREE_WALKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Test observation: read_input reads (not served by the file memo).
    static FILE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Test hook: called by remove_directory_at when a directory has been
    /// emptied, before it is left: the depth above it and its name.
    #[allow(clippy::type_complexity)]
    static REMOVAL_EMPTIED_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(usize, &OsStr)>>> =
        const { std::cell::RefCell::new(None) };
    /// Test hook: links and renames of a candidate outside `cas/` into it
    /// fail with EXDEV (two mounts of one filesystem).
    static FORCE_CANDIDATE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn count_link(linked: bool) {
    #[cfg(test)]
    LINK_COUNTS.with(|counts| {
        let (links, copies) = counts.get();
        counts.set(if linked {
            (links + 1, copies)
        } else {
            (links, copies + 1)
        });
    });
    #[cfg(not(test))]
    let _ = linked;
}

fn hard_link(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        let errno = FORCE_LINK_ERRNO.with(std::cell::Cell::get);
        if errno != 0 {
            return Err(io::Error::from_raw_os_error(errno));
        }
    }
    // A store file into the execution root being staged: through open
    // directories (root_dirs).
    if let Some(linked) = root_dirs::link(source, target) {
        return linked;
    }
    fs::hard_link(source, target)
}

/// `lstat` of `path`'s [`InodeState`], through open directories below the
/// execution root being staged (root_dirs).
fn staged_state(path: &Path) -> io::Result<InodeState> {
    match root_dirs::lstat(path) {
        Some(stat) => stat.map(|stat| stat_inode_state(&stat).0),
        None => fs::symlink_metadata(path).map(|metadata| inode_state(&metadata)),
    }
}

/// `symlink(text, path)`, through open directories below the execution
/// root being staged (root_dirs).
fn staged_symlink(text: &Path, path: &Path) -> io::Result<()> {
    root_dirs::symlink(text, path).unwrap_or_else(|| std::os::unix::fs::symlink(text, path))
}

/// `unlink(path)`, through open directories below the execution root being
/// staged (root_dirs).
fn staged_unlink(path: &Path) -> io::Result<()> {
    root_dirs::unlink(path).unwrap_or_else(|| fs::remove_file(path))
}

fn temporary(directory: &Path, stem: &str) -> PathBuf {
    directory.join(format!(
        ".tmp-{stem}-{}-{}",
        std::process::id(),
        NEXT_WORK.fetch_add(1, Ordering::Relaxed)
    ))
}

thread_local! {
    /// The work directory of the action this thread executes
    /// ([`CandidateDirectory`]): new store files are written there and
    /// linked into `cas/` once complete.
    static CANDIDATE_DIRECTORY: std::cell::RefCell<Option<Candidates>> =
        const { std::cell::RefCell::new(None) };
}

/// While alive, the store candidates this thread creates (a new blob's or
/// distinct copy's verified bytes, before they are linked to their name in
/// `cas/`, [`store_candidate`]) are written into the executing action's
/// work directory instead of `cas/` itself (P12): every entry created,
/// linked or removed in one directory takes that directory's lock, and
/// with every job creating its candidates in the one `cas/` directory (a
/// cold build's distinct copies, docs/HARDLINK_STAGING.md) those
/// operations serialized (8 jobs: as slow as one). A candidate is created,
/// verified, linked into `cas/` and unlinked again, so it changes `cas/`
/// once instead of three times. The work directory is on the cache's
/// filesystem (the completed entry is renamed from it into `actions/`); a
/// candidate a killed process leaves there goes with the work directory
/// (`sweep_work`). Only used when it is on `cas/`'s device.
struct CandidateDirectory {
    previous: Option<Candidates>,
}

/// This thread's candidate directory ([`CandidateDirectory`]).
struct Candidates {
    path: PathBuf,
}

impl CandidateDirectory {
    fn enter(work: &Path, cas: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        let same_device = match (fs::symlink_metadata(work), fs::symlink_metadata(cas)) {
            (Ok(work), Ok(cas)) => work.is_dir() && work.dev() == cas.dev(),
            _ => false,
        };
        let previous = CANDIDATE_DIRECTORY.with(|directory| {
            directory.replace(same_device.then(|| Candidates {
                path: work.to_path_buf(),
            }))
        });
        CandidateDirectory { previous }
    }
}

impl CandidateDirectory {
    /// This thread's candidate directory `directory` (a staging helper
    /// takes its action thread's, [`run_file_jobs`]).
    fn set(directory: Option<PathBuf>) -> Self {
        let previous = CANDIDATE_DIRECTORY
            .with(|current| current.replace(directory.map(|path| Candidates { path })));
        CandidateDirectory { previous }
    }
}

impl Drop for CandidateDirectory {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CANDIDATE_DIRECTORY.with(|directory| *directory.borrow_mut() = previous);
    }
}

/// A new temporary path for a store candidate of `cas` named after `stem`:
/// in this thread's [`CandidateDirectory`] when one is set, else in `cas`.
fn candidate_path(cas: &Path, stem: &str) -> PathBuf {
    if CANDIDATES_ACROSS_MOUNTS.load(Ordering::Relaxed) {
        return temporary(cas, stem);
    }
    CANDIDATE_DIRECTORY.with(|directory| match directory.borrow().as_ref() {
        Some(candidates) => temporary(&candidates.path, stem),
        None => temporary(cas, stem),
    })
}

/// Copy `source` to the new file `target` while hashing it; the copy must
/// have the expected digest.
fn copy_verified(source: &Path, target: &Path, expected: Sha256Digest) -> Result<(), String> {
    let mut input = File::open(source).map_err(|e| io_error("cannot read", source, e))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|e| io_error("cannot write", target, e))?;
    let mut hash = Sha256::new();
    with_copy_buffer(|buffer| -> Result<(), String> {
        loop {
            let count = input
                .read(buffer)
                .map_err(|e| io_error("cannot read", source, e))?;
            if count == 0 {
                return Ok(());
            }
            hash.update(&buffer[..count]);
            output
                .write_all(&buffer[..count])
                .map_err(|e| io_error("cannot write", target, e))?;
        }
    })?;
    if Sha256Digest(hash.finalize().into()) != expected {
        let _ = fs::remove_file(target);
        return Err(format!(
            "input '{}' changed while it was being staged",
            source.display()
        ));
    }
    Ok(())
}

/// Whether the blob for `input` is present and intact: a read-only regular
/// file with the right size and digest. A damaged blob is removed. An
/// intact blob's digest is known by its path from then on
/// ([`remember_owned`]): its name is its content, and this process forgets
/// it whenever it removes or replaces the blob.
fn blob_valid(blob: &Path, input: &Input) -> Result<bool, String> {
    Ok(blob_metadata(blob, input)?.is_some())
}

/// [`blob_valid`] with the valid blob's metadata (its one inspection).
fn blob_metadata(blob: &Path, input: &Input) -> Result<Option<fs::Metadata>, String> {
    let metadata = match store_metadata(blob) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("cannot inspect", blob, e)),
    };
    let intact = metadata.is_file()
        && metadata.permissions().mode() & 0o7777 == blob_mode(input)
        && metadata.size() == input.size
        && match memoized_digest(blob, &file_key(&metadata, true)) {
            Some(digest) => digest == input.digest,
            None => {
                let since = std::time::Instant::now();
                let intact = hash_file_from(blob, metadata.clone(), true, false)
                    .is_ok_and(|(digest, _)| digest == input.digest);
                if intact {
                    remember_owned(blob, &metadata, input.digest, None);
                }
                sandbox_prof::add(sandbox_prof::BLOB_HASH, since);
                intact
            }
        };
    if !intact {
        forget_produced(blob);
        remove_stale(blob)?;
        return Ok(None);
    }
    Ok(Some(metadata))
}

/// Whether `path` lies in the repository store below the canonical cache
/// root (`repositories/`). Its trees keep exactly one link per file: the
/// direct store rejects a hard-linked file when it verifies a tree
/// (crate::repository_store `regular_metadata`), so a blob linked to one
/// would make that repository re-execute and be republished on the next
/// command. Their bytes are copied into the store like any external file.
fn in_repository_store(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .is_ok_and(|rest| rest.starts_with("repositories"))
}

/// The store blob of `input`, created on first use: by hardlinking a file
/// the cache owns that already has the blob's mode (a published output or
/// fresh execution-root output; never a repository's file,
/// [`in_repository_store`]), otherwise by one verified copy. Concurrent
/// creators agree on the first linked inode.
fn ensure_blob(cas: &Path, input: &Input, root: &Path) -> Result<PathBuf, String> {
    ensure_blob_hashed(cas, input, root, None)
}

/// [`ensure_blob`] for an input whose digest this process computed by
/// reading its file in the state `hashed` (an output being published): a
/// blob linked from that very state is not read again. A blob this process
/// creates is known by its path from then on ([`remember_owned`]), in the
/// state its content was established in (read, or copied while hashed).
fn ensure_blob_hashed(
    cas: &Path,
    input: &Input,
    root: &Path,
    hashed: Option<FileKey>,
) -> Result<PathBuf, String> {
    let blob = blob_path(cas, input);
    if blob_valid(&blob, input)? {
        return Ok(blob);
    }
    // A compiled-in input whose blob vanished: stored again.
    let embedded = embedded_blobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&input.path)
        .copied();
    if let Some(bytes) = embedded
        && input.path == blob
    {
        return store_bytes(cas, bytes, input.executable);
    }
    // Workers of one process that need the same new blob create it once
    // (the others wait, then find it valid) instead of copying in parallel.
    static STRIPES: [Mutex<()>; CREATING_STRIPES] = [const { Mutex::new(()) }; CREATING_STRIPES];
    let since = std::time::Instant::now();
    let _creating = creating(&STRIPES, input, 0);
    sandbox_prof::add(sandbox_prof::BLOB_STRIPE, since);
    if blob_valid(&blob, input)? {
        return Ok(blob);
    }
    let since = std::time::Instant::now();
    // (Twice at most: a candidate that cannot be linked into `cas/` is made
    // again there, [`store_candidate`].)
    let mut placed = false;
    for _ in 0..2 {
        let candidate = candidate_path(cas, &input.digest.hex());
        let linked = input.path.starts_with(root)
            && !in_repository_store(root, &input.path)
            && input.mode == blob_mode(input)
            && hard_link(&input.path, &candidate).is_ok();
        let state = if linked {
            let metadata = fs::symlink_metadata(&candidate)
                .map_err(|e| io_error("cannot inspect", &candidate, e))?;
            // The input's own inode: read again unless this process read
            // exactly this state of it (the caller, or the memo of the
            // input's path).
            let key = file_key(&metadata, true);
            if hashed != Some(key) && memoized_digest(&input.path, &key) != Some(input.digest) {
                let (digest, _) = hash_file_from(&candidate, metadata.clone(), true, false)?;
                if digest != input.digest {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!(
                        "input '{}' changed while it was being staged",
                        input.path.display()
                    ));
                }
            }
            metadata
        } else {
            copy_candidate(&input.path, &candidate, input)?
        };
        match store_candidate(&candidate, &blob, || blob_valid(&blob, input))? {
            Some(stored) => {
                if stored {
                    remember_created(&blob, &state, input.digest);
                }
                placed = true;
                break;
            }
            None => continue,
        }
    }
    sandbox_prof::add(sandbox_prof::BLOB_CREATE, since);
    // (The second candidate is in `cas/` itself, which always stores.)
    if !placed {
        return Err(format!("cannot store '{}'", blob.display()));
    }
    Ok(blob)
}

/// The locks of the store files being created ([`creating`]): 1,024, so
/// that creating one content's file rarely waits for another content's
/// (64 before P12).
const CREATING_STRIPES: usize = 1024;

/// The lock of `stripes` for `input`'s content and distinct-copy
/// `ordinal` (0: the blob), held while creating that store file.
fn creating<'a>(
    stripes: &'a [Mutex<()>; CREATING_STRIPES],
    input: &Input,
    ordinal: usize,
) -> std::sync::MutexGuard<'a, ()> {
    let prefix = usize::from(u16::from_le_bytes([input.digest.0[0], input.digest.0[1]]));
    let stripe = prefix.wrapping_add(ordinal.wrapping_mul(0x9E37)) % stripes.len();
    stripes[stripe].lock().unwrap_or_else(|e| e.into_inner())
}

/// Copy `source` to the new store candidate `candidate` for `input`
/// (verified: the copy must hold the keyed digest), with the blob's mode.
/// Returns the candidate's lstat.
fn copy_candidate(source: &Path, candidate: &Path, input: &Input) -> Result<fs::Metadata, String> {
    if input.size <= BUFFER_BYTES as u64 {
        return copy_small_candidate(source, candidate, input);
    }
    // An executable blob must be an inode no child can hold open for
    // writing: re-created under the exclusive spawn lock (a kernel copy,
    // `spawn_lock::seal`) only when a process start may have overlapped
    // the verified copy's write (P11: every distinct-inode copy of a tree
    // file is 0555; a second copy under the lock for each of them held up
    // every process start).
    let before = (input.executable != 0)
        .then(crate::spawn_lock::spawn_snapshot)
        .flatten();
    copy_verified(source, candidate, input.digest)?;
    if input.executable != 0 {
        let since = std::time::Instant::now();
        let sealing = crate::spawn_lock::spawned_since(before);
        crate::spawn_lock::seal_if_spawned(candidate, before)
            .map_err(|e| io_error("cannot seal", candidate, e))?;
        if sealing {
            sandbox_prof::add(sandbox_prof::SEAL, since);
        }
    }
    set_mode(candidate, blob_mode(input))?;
    fs::symlink_metadata(candidate).map_err(|e| io_error("cannot inspect", candidate, e))
}

/// [`copy_candidate`] of a file of at most [`BUFFER_BYTES`] (P12): read
/// whole and verified first, then written in one go, so its write
/// descriptor is open only for that write and a process start rarely
/// overlaps it (`spawn_lock::seal_if_spawned`: a cold examples-frontend
/// build sealed one in thirty copies, each waiting for the exclusive
/// lock); a store file is read, and the candidate made, moved and
/// inspected, through open directories (root_dirs, [`CandidateDirectory`]).
fn copy_small_candidate(
    source: &Path,
    candidate: &Path,
    input: &Input,
) -> Result<fs::Metadata, String> {
    let mut file = root_dirs::open_store_file(source)
        .unwrap_or_else(|| File::open(source))
        .map_err(|e| io_error("cannot read", source, e))?;
    with_copy_buffer(|buffer| -> Result<fs::Metadata, String> {
        let mut length = 0;
        // Up to one byte past the keyed size: a longer file is a change.
        let wanted = usize::try_from(input.size)
            .unwrap_or(usize::MAX)
            .saturating_add(1)
            .min(buffer.len());
        while length < wanted {
            match file.read(&mut buffer[length..wanted]) {
                Ok(0) => break,
                Ok(count) => length += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io_error("cannot read", source, error)),
            }
        }
        drop(file);
        let bytes = &buffer[..length];
        if length as u64 != input.size || digest(bytes) != input.digest {
            return Err(format!(
                "input '{}' changed while it was being staged",
                source.display()
            ));
        }
        let before = (input.executable != 0)
            .then(crate::spawn_lock::spawn_snapshot)
            .flatten();
        let mut output =
            create_candidate(candidate).map_err(|e| io_error("cannot write", candidate, e))?;
        let written = output
            .write_all(bytes)
            .and_then(|()| {
                rustix::fs::fchmod(&output, mode_of(blob_mode(input))).map_err(io::Error::from)
            })
            .and_then(|()| output.metadata());
        drop(output);
        let metadata = written.map_err(|e| io_error("cannot write", candidate, e))?;
        if input.executable != 0 && crate::spawn_lock::spawned_since(before) {
            let since = std::time::Instant::now();
            crate::spawn_lock::seal(candidate)
                .map_err(|e| io_error("cannot seal", candidate, e))?;
            sandbox_prof::add(sandbox_prof::SEAL, since);
            return fs::symlink_metadata(candidate)
                .map_err(|e| io_error("cannot inspect", candidate, e));
        }
        Ok(metadata)
    })
}

/// The new store candidate `candidate` ([`candidate_path`]) created for
/// writing, through its open directory when it is this thread's
/// [`CandidateDirectory`] or `cas/`.
fn create_candidate(candidate: &Path) -> io::Result<File> {
    match candidate_directory_of(candidate) {
        Some((directory, name)) => rustix::fs::openat(
            &*directory,
            name,
            rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::from_raw_mode(0o644),
        )
        .map(File::from)
        .map_err(io::Error::from),
        None => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate),
    }
}

/// The open directory of the store candidate `candidate` (this thread's
/// [`CandidateDirectory`], or `cas/`) and its name, while this thread
/// stages an execution root (root_dirs: the descriptors live as long as
/// the staging); None otherwise (the caller uses the path).
fn candidate_directory_of(candidate: &Path) -> Option<(Arc<std::os::fd::OwnedFd>, &OsStr)> {
    let (parent, name) = (candidate.parent()?, candidate.file_name()?);
    let own = CANDIDATE_DIRECTORY.with(|directory| {
        directory
            .borrow()
            .as_ref()
            .is_some_and(|candidates| candidates.path == parent)
    });
    if own {
        return root_dirs::opened(parent).map(|fd| (fd, name));
    }
    root_dirs::store_of(candidate)
}

/// Run `body` with this thread's copy buffer ([`BUFFER_BYTES`], allocated
/// once per thread: a small file's copy no longer zeroes a fresh MiB).
fn with_copy_buffer<T>(body: impl FnOnce(&mut [u8]) -> T) -> T {
    thread_local! {
        static COPY_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    COPY_BUF.with(|buffer| match buffer.try_borrow_mut() {
        Ok(mut buffer) => {
            if buffer.len() < BUFFER_BYTES {
                buffer.resize(BUFFER_BYTES, 0);
            }
            body(&mut buffer)
        }
        // (Re-entered: a buffer of its own.)
        Err(_) => body(&mut vec![0; BUFFER_BYTES]),
    })
}

/// Distinct copies created by this process (P11 profile).
static COPIES_CREATED: AtomicU64 = AtomicU64::new(0);

/// The `ordinal`th distinct copy (from 1) of `input`'s blob,
/// `cas/<digest>-<mode>.<ordinal>`: the blob's bytes and mode in an inode
/// of its own, for the `ordinal`th further distinct artifact with that
/// content in one execution root ([`DistinctInodes`]).
fn copy_path(cas: &Path, input: &Input, ordinal: usize) -> PathBuf {
    cas.join(format!("{}-{:o}.{ordinal}", input.digest, blob_mode(input)))
}

/// [`copy_path`] of `input`, created on first use by a verified copy of its
/// blob ([`ensure_blob`]) and from then on kept like a blob: valid while it
/// is a read-only regular file with the blob's mode, size and digest
/// ([`blob_valid`]), known by its path to this process once created or
/// validated, removed when damaged ([`check_staged`]).
fn ensure_copy(cas: &Path, input: &Input, root: &Path, ordinal: usize) -> Result<PathBuf, String> {
    let copy = copy_path(cas, input, ordinal);
    if blob_valid(&copy, input)? {
        return Ok(copy);
    }
    let blob = ensure_blob(cas, input, root)?;
    // Not ensure_blob's stripes: it holds them while creating the blob.
    static STRIPES: [Mutex<()>; CREATING_STRIPES] = [const { Mutex::new(()) }; CREATING_STRIPES];
    let since = std::time::Instant::now();
    let _creating = creating(&STRIPES, input, ordinal);
    sandbox_prof::add(sandbox_prof::COPY_STRIPE, since);
    if blob_valid(&copy, input)? {
        return Ok(copy);
    }
    let since = std::time::Instant::now();
    // (Twice at most: a candidate that cannot be linked into `cas/` is made
    // again there, [`store_candidate`].)
    let mut placed = false;
    for _ in 0..2 {
        let candidate = candidate_path(cas, &input.digest.hex());
        let state = match copy_candidate(&blob, &candidate, input) {
            Ok(state) => state,
            // The blob vanished since it was ensured (a concurrent
            // collection removes unlinked blobs, docs/CACHE_GC.md): ensured
            // once more.
            Err(_) if fs::symlink_metadata(&blob).is_err() => {
                let _ = fs::remove_file(&candidate);
                let blob = ensure_blob(cas, input, root)?;
                copy_candidate(&blob, &candidate, input)?
            }
            Err(error) => {
                let _ = fs::remove_file(&candidate);
                return Err(error);
            }
        };
        match store_candidate(&candidate, &copy, || blob_valid(&copy, input))? {
            Some(stored) => {
                if stored {
                    COPIES_CREATED.fetch_add(1, Ordering::Relaxed);
                    remember_created(&copy, &state, input.digest);
                }
                placed = true;
                break;
            }
            None => continue,
        }
    }
    sandbox_prof::add(sandbox_prof::COPY_CREATE, since);
    // (The second candidate is in `cas/` itself, which always stores.)
    if !placed {
        return Err(format!("cannot store '{}'", copy.display()));
    }
    Ok(copy)
}

/// Move the store candidate `candidate` into place as `blob` (a hardlink;
/// over an invalid blob, or where hardlinks fail, a rename) and remove the
/// candidate's name. Whether `blob` is now the candidate's inode: not when a
/// concurrent creator's blob is there and `valid`. None: a candidate
/// outside `cas/` (the action's work directory, [`CandidateDirectory`])
/// could not be linked into it (`EXDEV`: another mount of the filesystem,
/// which the device check cannot tell, such as two bind mounts); it is
/// removed, candidates are made in `cas/` from then on
/// ([`CANDIDATES_ACROSS_MOUNTS`]) and the caller makes this one again.
fn store_candidate(
    candidate: &Path,
    blob: &Path,
    valid: impl FnOnce() -> Result<bool, String>,
) -> Result<Option<bool>, String> {
    let rename = || {
        // Replaced: whatever this process knew of the file there is void.
        forget_produced(blob);
        #[cfg(test)]
        if candidate.parent() != blob.parent() && FORCE_CANDIDATE_EXDEV.with(std::cell::Cell::get) {
            return Err(io_error(
                "cannot store",
                blob,
                io::Error::from_raw_os_error(rustix::io::Errno::XDEV.raw_os_error()),
            ));
        }
        fs::rename(candidate, blob)
            .map(|()| true)
            .map_err(|e| io_error("cannot store", blob, e))
    };
    let stored = match link_candidate(candidate, blob) {
        Ok(()) => Ok(Some(true)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match valid() {
            Ok(true) => Ok(Some(false)),
            Ok(false) => rename().map(Some),
            Err(error) => Err(error),
        },
        Err(e)
            if e.raw_os_error() == Some(rustix::io::Errno::XDEV.raw_os_error())
                && candidate.parent() != blob.parent() =>
        {
            CANDIDATES_ACROSS_MOUNTS.store(true, Ordering::Relaxed);
            Ok(None)
        }
        // A filesystem without hardlinks still allows a rename.
        Err(_) => rename().map(Some),
    };
    let removed = match candidate_directory_of(candidate) {
        Some((directory, name)) => {
            rustix::fs::unlinkat(&*directory, name, rustix::fs::AtFlags::empty())
                .map_err(io::Error::from)
        }
        None => fs::remove_file(candidate),
    };
    // (A stale descriptor: by path.)
    if removed.is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        let _ = fs::remove_file(candidate);
    }
    stored
}

/// Set when a candidate in an action's work directory could not be linked
/// into `cas/` ([`store_candidate`]): from then on this process makes its
/// candidates in `cas/` ([`candidate_path`]), as before P12.
static CANDIDATES_ACROSS_MOUNTS: AtomicBool = AtomicBool::new(false);

/// `link(candidate, blob)` for [`store_candidate`], through the open
/// directories of both when known (P12, root_dirs). `ENOENT` there (a
/// directory replaced since it was opened: a removed cache made again)
/// forgets the descriptors and links by path, as root_dirs::link does.
fn link_candidate(candidate: &Path, blob: &Path) -> io::Result<()> {
    #[cfg(test)]
    if candidate.parent() != blob.parent() && FORCE_CANDIDATE_EXDEV.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(
            rustix::io::Errno::XDEV.raw_os_error(),
        ));
    }
    if let (Some((from, from_name)), Some((to, to_name))) =
        (candidate_directory_of(candidate), root_dirs::store_of(blob))
    {
        match rustix::fs::linkat(
            &*from,
            from_name,
            &*to,
            to_name,
            rustix::fs::AtFlags::empty(),
        ) {
            Err(rustix::io::Errno::NOENT) => {
                for directory in [candidate.parent(), blob.parent()].into_iter().flatten() {
                    root_dirs::forget(directory);
                }
            }
            result => return result.map_err(io::Error::from),
        }
    }
    fs::hard_link(candidate, blob)
}

/// `blob`, which this process just created as the inode it established
/// the content `digest` of in the state `state`, is known by its path from
/// now on ([`remember_owned`]) when it still shows that state.
fn remember_created(blob: &Path, state: &fs::Metadata, digest: Sha256Digest) {
    if let Ok(metadata) = store_metadata(blob)
        && metadata.is_file()
        && file_key(&metadata, true) == file_key(state, true)
    {
        remember_owned(blob, &metadata, digest, None);
    }
}

/// A failed [`link_or_copy_detail`]: the blob vanished (neither linkable
/// nor readable), or any other error.
enum LinkFailure {
    BlobMissing(String),
    Other(String),
}

/// Link `blob` to `target`, or copy it when the hardlink fails
/// (HardlinkedSandboxedSpawn.hardLinkRecursive, :85-102).
fn link_or_copy(blob: &Path, target: &Path, mode: u32) -> Result<(), String> {
    link_or_copy_detail(blob, target, mode).map_err(|failure| match failure {
        LinkFailure::BlobMissing(error) | LinkFailure::Other(error) => error,
    })
}

/// [`link_or_copy`] of the blob [`ensure_blob`] returned for `input`. The
/// blob can disappear between ensure_blob's validity check and the link
/// (another process removing it as damaged, a store cleanup): then the
/// blob is ensured once more and linked again; a second disappearance is
/// an error.
fn link_ensured_blob(
    cas: &Path,
    root: &Path,
    input: &Input,
    target: &Path,
    mode: u32,
) -> Result<PathBuf, String> {
    link_ensured(|| ensure_blob(cas, input, root), target, mode)
}

/// [`link_ensured_blob`] of the store file `ensure` returns (a blob, or a
/// distinct copy of one, [`ensure_copy`]).
fn link_ensured(
    ensure: impl Fn() -> Result<PathBuf, String>,
    target: &Path,
    mode: u32,
) -> Result<PathBuf, String> {
    let mut clock = std::time::Instant::now();
    let since = clock;
    let blob = ensure()?;
    sandbox_prof::add(sandbox_prof::ENSURE_NEW, since);
    // (Also counted in the caller's PART_BLOB_LINK.)
    staging_part(PART_BLOB_ENSURE, &mut clock);
    #[cfg(test)]
    if REMOVE_BLOB_BEFORE_LINK.with(|hook| hook.replace(false)) {
        let _ = fs::remove_file(&blob);
    }
    match link_or_copy_detail(&blob, target, mode) {
        Ok(()) => Ok(blob),
        Err(LinkFailure::BlobMissing(_)) => {
            let blob = ensure()?;
            link_or_copy(&blob, target, mode)?;
            Ok(blob)
        }
        Err(LinkFailure::Other(error)) => Err(error),
    }
}

fn link_or_copy_detail(blob: &Path, target: &Path, mode: u32) -> Result<(), LinkFailure> {
    let other = LinkFailure::Other;
    let since = std::time::Instant::now();
    let linked = hard_link(blob, target);
    sandbox_prof::add(sandbox_prof::LINK, since);
    match linked {
        Ok(()) => {
            count_link(true);
            Ok(())
        }
        Err(_) => {
            let mut input = File::open(blob).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    LinkFailure::BlobMissing(io_error("cannot read", blob, e))
                } else {
                    LinkFailure::Other(io_error("cannot read", blob, e))
                }
            })?;
            crate::spawn_lock::exclusive(mode & 0o111 != 0, || {
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(target)
                    .map_err(|e| other(io_error("cannot write", target, e)))?;
                io::copy(&mut input, &mut output)
                    .map_err(|e| other(io_error("cannot copy", target, e)))?;
                Ok(())
            })?;
            set_mode(target, mode).map_err(other)?;
            count_link(false);
            Ok(())
        }
    }
}

/// State of a staged inode that a process can change in place.
#[derive(Clone, Copy, PartialEq, Eq)]
struct InodeState {
    inode: u64,
    size: u64,
    mtime: (i64, i64),
    mode: u32,
}

fn inode_state(metadata: &fs::Metadata) -> InodeState {
    InodeState {
        inode: metadata.ino(),
        size: metadata.size(),
        mtime: (metadata.mtime(), metadata.mtime_nsec()),
        mode: metadata.permissions().mode() & 0o7777,
    }
}

/// What staging placed ([`stage_inputs`]): the staged files, and the
/// sibling names bound for them, whose rebinding by a concurrent command
/// while the process runs keeps its result from being persisted
/// ([`Staging::names_unchanged`]).
#[derive(Default)]
struct Staging {
    files: Vec<StagedFile>,
    /// The persistent execution root's placed tree artifacts
    /// (local_execroot), each checked file by file after the process like
    /// `files`, at its place among them ([`check_staging`]).
    trees: Vec<local_execroot::StagedTree>,
    /// A standalone spawn in the persistent execution root, registered
    /// while its staging lives (local_execroot: the placements it may use
    /// are kept until then).
    _running: Option<local_execroot::RunningSpawn>,
    names: sibling_names::Bindings,
    /// The persistent execution root's (local_execroot): the live sources
    /// a spawn reads there, checked after the process like `files` but a
    /// change only keeps the result from being persisted (genuine's
    /// `--guard_against_concurrent_changes=lite`); the inputs whose path
    /// in the execution root reaches their file through a link, each with
    /// the file it must still resolve to; and the first input found
    /// changed already when it was placed.
    live: Vec<StagedFile>,
    links: Vec<(PathBuf, PathBuf)>,
    concurrent: Option<PathBuf>,
}

impl std::ops::Deref for Staging {
    type Target = Vec<StagedFile>;

    fn deref(&self) -> &Vec<StagedFile> {
        &self.files
    }
}

impl Staging {
    /// After the process of `what`: whether no sibling name its inputs were
    /// given was rebound meanwhile (crate::action::sibling_names), i.e.
    /// whether its result may be persisted.
    fn names_unchanged(&self, what: &str) -> bool {
        self.names.unchanged(what)
    }
}

/// A staged input file: its destination, the file it shares its inode with
/// (a store blob, or the repository tree file a link names) and its state.
struct StagedFile {
    destination: PathBuf,
    blob: PathBuf,
    state: InodeState,
    /// A link to a repository tree's file ([`stage_tree_link`]) or to a live
    /// source ([`stage_live_link`]; `blob` is then the source's path): the
    /// keyed digest, which that path must still hold after the process
    /// (with the mode in `state`); the file is never removed. `None` for a
    /// `cas/` blob, which a modification removes.
    tree_link: Option<Sha256Digest>,
    /// A tree file's change time as staged (compared after the process);
    /// unused for a blob, whose change time every link moves.
    ctime: (i64, i64),
    /// The tree file's directory, opened once per staging
    /// ([`tree_file_metadata`]): its inspections after the process go
    /// through it too.
    tree_directory: Option<Arc<TreeDirectory>>,
    /// A live source link ([`stage_live_link`]): after the process the
    /// source must be the staged inode — another inode at its path, or
    /// none, is a modification even when it holds the keyed content (the
    /// process may have read other bytes meanwhile: `git stash` and `pop`,
    /// a checkout and back, a save and an undo); only a change time alone
    /// on the same inode is re-checked by content.
    live: bool,
}

/// The distinct artifacts staged from each store blob into one execution
/// root (an action's, or a test's runfiles), in staging order. Identical
/// contents share one blob, but distinct artifacts are distinct files in
/// Bazel: its sandboxes link every input to its own execroot file or
/// source, its runfiles trees link to those, and its outputs are separate
/// files. One inode for two of them made `tar`, `bsdtar`/mtree, `cp -a`
/// and `rsync -H` record a hard link between them (rules_js's
/// `js_image_layer` stored a copied `package.json` as a hard link to the
/// identical file of a Next.js standalone tree, and a consumer extracting
/// only the former lost it). The first artifact of a content is staged
/// from the blob, the `n`th further one from the blob's `n`th distinct
/// copy ([`ensure_copy`]); one artifact keeps one inode at all its paths
/// (its execution path, runfiles, `actions.symlink` aliases, which resolve
/// to the artifact they name). Keyed by the blob's content and mode, and by
/// the artifact's resolved path, borrowed from the staged inputs.
#[derive(Default)]
struct DistinctInodes<'a>(HashMap<(Sha256Digest, u32), Artifacts<'a>>);

/// The distinct artifacts of one blob: the first, then the further ones by
/// their ordinal (from 1).
struct Artifacts<'a> {
    first: &'a Path,
    further: HashMap<&'a Path, usize>,
}

impl<'a> DistinctInodes<'a> {
    /// The ordinal of `input`'s artifact (its resolved path) among the
    /// distinct artifacts staged from its blob so far: 0 for the first.
    fn ordinal(&mut self, input: &'a Input) -> usize {
        let artifact = input.path.as_path();
        match self.0.entry((input.digest, blob_mode(input))) {
            hash_map::Entry::Vacant(entry) => {
                entry.insert(Artifacts {
                    first: artifact,
                    further: HashMap::new(),
                });
                0
            }
            hash_map::Entry::Occupied(entry) => {
                let artifacts = entry.into_mut();
                if artifacts.first == artifact {
                    return 0;
                }
                let next = artifacts.further.len() + 1;
                *artifacts.further.entry(artifact).or_insert(next)
            }
        }
    }
}

/// Stage `input` as the hardlink of its store blob, or of the blob's
/// distinct copy for the `ordinal`th distinct artifact of its content
/// ([`DistinctInodes::ordinal`]) in this execution root.
fn stage_blob(
    cas: &Path,
    root: &Path,
    input: &Input,
    execroot: &Path,
    destination: &Path,
    ordinal: usize,
    kept: Option<&reuse::Placed>,
) -> Result<StagedFile, String> {
    let mut clock = std::time::Instant::now();
    let target = execroot.join(destination);
    if ordinal > 0 {
        sandbox_prof::count(sandbox_prof::COPY_USED, 1);
    }
    // A reused execution root's link of the same store file in the state it
    // was staged in (reuse::reconcile): kept when that store file is valid
    // and still that inode — what linking it now would give.
    // The kept link and the store file are one inode, so the store file's
    // state (inspected once, also to validate it) is the link's: it must
    // be the state staged and checked before (reuse::reconcile may trust a
    // kept entry without inspecting it).
    if let Some(reuse::Placed::Blob { blob, state }) = kept {
        let current = match ordinal {
            0 => {
                let ensured = blob_path(cas, input);
                blob_metadata(&ensured, input)?.map(|metadata| (ensured, metadata))
            }
            ordinal => {
                let ensured = ensure_copy(cas, input, root, ordinal)?;
                store_metadata(&ensured)
                    .ok()
                    .map(|metadata| (ensured, metadata))
            }
        };
        sandbox_prof::add(sandbox_prof::ENSURE_KEPT, clock);
        if let Some((ensured, metadata)) = current
            && ensured == *blob
            && inode_state(&metadata) == *state
        {
            staging_part(PART_BLOB_ENSURE, &mut clock);
            return Ok(StagedFile {
                destination: destination.to_path_buf(),
                blob: ensured,
                state: *state,
                tree_link: None,
                ctime: (0, 0),
                tree_directory: None,
                live: false,
            });
        }
        staged_unlink(&target).map_err(|e| io_error("cannot remove", &target, e))?;
    }
    if let Some(parent) = target.parent() {
        ensure_directory(parent)?;
    }
    staging_part(PART_DIRECTORIES, &mut clock);
    let blob = match ordinal {
        0 => link_ensured_blob(cas, root, input, &target, blob_mode(input))?,
        ordinal => link_ensured(
            || ensure_copy(cas, input, root, ordinal),
            &target,
            blob_mode(input),
        )?,
    };
    staging_part(PART_BLOB_LINK, &mut clock);
    let since = clock;
    let state = staged_state(&target).map_err(|e| io_error("cannot inspect", &target, e))?;
    sandbox_prof::add(sandbox_prof::INSPECT, since);
    staging_part(PART_BLOB_INSPECT, &mut clock);
    Ok(StagedFile {
        destination: destination.to_path_buf(),
        blob,
        state,
        tree_link: None,
        ctime: (0, 0),
        tree_directory: None,
        live: false,
    })
}

/// Stage `input`, a file of a published repository tree, as an absolute
/// symlink to that file instead of a hardlinked blob, wherever the process
/// sees it: at its own path (`external/<repo>/...`), as an
/// `actions.symlink` alias's generated artifact, or as a runfile (a tool's
/// runfiles tree in an action, a test's runfiles). Bazel presents such a
/// file as a symlink into `<output_base>/external/<repo>` (the runfiles
/// tree's links, SymlinkTreeHelper; the symlinked sandbox,
/// SymlinkedSandboxedSpawn; the execroot's `external/` symlink forest), so a
/// program that finds its installation through its own resolved path finds
/// it complete in the tree: rules_nodejs's `bin/node` wrapper follows its
/// own links and runs the undeclared `nodejs/bin/node` beside it, CPython
/// searches `lib/python3.X` from `realpath(argv[0])` (Modules/getpath.py),
/// and rules_python's PyCompile runs `bazel-out/.../python/private/python3`,
/// an alias of the interpreter (`current_interpreter_executable`) whose
/// blob, staged there, resolved to itself: `Could not find platform
/// independent libraries`.
/// Once linked, the tree's file must still hold exactly the keyed input —
/// its size, mode and content, which is hashed again (see below) like a
/// blob's — and after the process the file at its path must be that inode
/// unchanged or a file with the keyed content and mode ([`check_staged`]).
fn stage_tree_link(
    input: &Input,
    execroot: &Path,
    destination: &Path,
    staged: &mut Vec<StagedFile>,
    kept: Option<&reuse::Placed>,
) -> Result<(), String> {
    let mut clock = std::time::Instant::now();
    // A reused execution root's symlink with this tree file's path as its
    // text (reuse::reconcile) is the link made now; the file is checked
    // below as for a new link.
    if !matches!(kept, Some(reuse::Placed::TreeLink(_))) {
        let target = execroot.join(destination);
        if let Some(parent) = target.parent() {
            ensure_directory(parent)?;
        }
        staging_part(PART_DIRECTORIES, &mut clock);
        let since = clock;
        staged_symlink(&input.path, &target).map_err(|e| io_error("cannot link", &target, e))?;
        sandbox_prof::add(sandbox_prof::TREE_SYMLINK, since);
        staging_part(PART_TREE_LINK, &mut clock);
    }
    staged.push(tree_link_state(input, destination)?);
    staging_part(PART_TREE_INSPECT, &mut clock);
    Ok(())
}

/// What [`stage_tree_link`] checks of the tree file a link names (also for
/// a repository file the persistent execution root presents through its
/// `external/<repo>` link, crate::action::local_execroot): it must hold the
/// keyed size, mode and content, in the state recorded for the check after
/// the process.
fn tree_link_state(input: &Input, destination: &Path) -> Result<StagedFile, String> {
    // Verified in a settled state before ([`verified_tree_files`]): that
    // state is the staged one, and the check after the process compares
    // the file with it, its change time included.
    if let Some(verified) = verified_tree_file(&input.path)
        && verified.digest == input.digest
        && verified.state.size == input.size
        && verified.state.mode == input.mode
    {
        TREE_VERIFIED_HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(StagedFile {
            destination: destination.to_path_buf(),
            blob: input.path.clone(),
            state: verified.state,
            tree_link: Some(input.digest),
            ctime: verified.ctime,
            tree_directory: tree_directory(&input.path),
            live: false,
        });
    }
    let start = SystemTime::now();
    let (metadata, tree_directory) =
        tree_file_metadata(&input.path).map_err(|e| io_error("cannot inspect", &input.path, e))?;
    let changed = || {
        format!(
            "input '{}' changed while it was being staged",
            input.path.display()
        )
    };
    if !metadata.is_file()
        || metadata.size() != input.size
        || metadata.permissions().mode() & 0o7777 != input.mode
    {
        return Err(changed());
    }
    let (digest, metadata) = hash_linked_file(&input.path, metadata)?;
    if digest != input.digest {
        return Err(changed());
    }
    let state = inode_state(&metadata);
    let ctime = (metadata.ctime(), metadata.ctime_nsec());
    if settled(&metadata, start, false) {
        remember_tree_file(
            &input.path,
            VerifiedTreeFile {
                state,
                ctime,
                digest,
            },
        );
    }
    Ok(StagedFile {
        destination: destination.to_path_buf(),
        blob: input.path.clone(),
        state,
        tree_link: Some(input.digest),
        ctime,
        tree_directory,
        live: false,
    })
}

/// Tree links staged from [`verified_tree_files`] (`PERF-STAGE staging`).
static TREE_VERIFIED_HITS: AtomicU64 = AtomicU64::new(0);

/// Whether `input` is a file outside the cache — a workspace source, a
/// local repository's file, what an `actions.symlink` alias of one resolves
/// to — which staging presents as a link to the live file
/// ([`stage_live_link`]).
fn live_source(root: &Path, input: &Input) -> bool {
    #[cfg(test)]
    if !LIVE_SOURCE_ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|live| input.path.starts_with(live))
    {
        return false;
    }
    live_sources_enabled() && input.path.is_absolute() && !input.path.starts_with(root)
}

/// Whether staging may link `input` live ([`live_source`]) for a spawn that
/// can write below `excluded` (besides its execution root: the sandboxed
/// strategy's writable roots, crate::sandbox::writable_roots). A source
/// below one stays a read-only blob, so the sandbox still refuses a write
/// to it (`EACCES`) where a link would let it edit the user's file — a
/// workspace below `/tmp`, TMPDIR, `/dev/shm` or a
/// `--sandbox_writable_path`.
fn live_link_allowed(root: &Path, input: &Input, excluded: &[PathBuf]) -> bool {
    live_source(root, input)
        && !excluded
            .iter()
            .any(|writable| input.path.starts_with(writable))
}

/// `BAZEL_RS_LIVE_SOURCES=0` stages every source as its blob, as before
/// live links (docs/INPUT_MODES.md).
fn live_sources_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("BAZEL_RS_LIVE_SOURCES").is_none_or(|value| value != "0"))
}

/// Test seam: unit tests stage the sources below these directories as live
/// links ([`live_source`]); every other source of a unit test keeps blob
/// staging whatever its age, so tests of the blob mechanics do not depend
/// on how long they take.
#[cfg(test)]
static LIVE_SOURCE_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Whether the filesystem of device `device` (holding `path`) stamps times
/// from this host's clock (reuse::local_clock_path), once per device.
fn local_clock_device(device: u64, path: &Path) -> bool {
    static DEVICES: OnceLock<RwLock<FxHashMap<u64, bool>>> = OnceLock::new();
    let devices = DEVICES.get_or_init(Default::default);
    if let Some(local) = devices
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&device)
    {
        return *local;
    }
    let local = reuse::local_clock_path(path);
    devices
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(device, local);
    local
}

/// Whether `metadata`'s modification time is at least the racy margin
/// (crate::digest_memo::RACY_MARGIN) older than `start` (not in the
/// future): any write from `start` on stamps a later one, at every
/// timestamp granularity up to the margin.
fn modified_before_margin(metadata: &fs::Metadata, start: SystemTime) -> bool {
    u64::try_from(metadata.mtime())
        .ok()
        .and_then(|seconds| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(
                seconds,
                u32::try_from(metadata.mtime_nsec().clamp(0, 999_999_999)).unwrap_or(0),
            ))
        })
        .and_then(|time| time.checked_add(crate::digest_memo::RACY_MARGIN))
        .is_some_and(|time| time <= start)
}

/// Stage `input`, a file outside the cache ([`live_source`]), as genuine's
/// sandboxes and execroot symlink forest present a source: an absolute
/// symlink to the live file, so the process sees the source's own mode,
/// modification time and link (a tool copying or archiving its inputs —
/// `cp -p`, tar, zip, wheel builders — records them as genuine's does; a
/// store blob shows its read-only mode and creation time, B34,
/// docs/INPUT_MODES.md). No store file is staged, so nothing the process
/// does through the link can reach the store.
///
/// Only a settled file on a filesystem stamped by this host's clock is
/// linked: it must hold the keyed size, mode and content now (hashed by its
/// change-time key, like a tree file), with a modification time at least
/// the racy margin old ([`modified_before_margin`]; the change time need
/// not be settled), so any write while the process runs shows another
/// modification time, and any metadata change another change time. The
/// check after the process ([`check_staged`]) requires the staged inode
/// ([`StagedFile::live`]): unchanged, or with a new change time alone and
/// still the keyed content and mode; another state, another inode or none
/// fails the action (`input dependency ... was modified during
/// execution.`). Returns false, staging nothing, when the
/// file is not the keyed one now, not settled, or its filesystem's clock is
/// another host's: the caller stages its blob instead (the keyed content's
/// blob keeps the snapshot of a source edited since the key, as before).
fn stage_live_link(
    input: &Input,
    execroot: &Path,
    destination: &Path,
    staged: &mut Vec<StagedFile>,
    kept: Option<&reuse::Placed>,
) -> Result<bool, String> {
    let mut clock = std::time::Instant::now();
    let start = SystemTime::now();
    // Anything but the keyed, settled file on a local-clock filesystem
    // stages the blob: the keyed content's blob, when the store has it,
    // keeps the snapshot of a source edited since the key (as before
    // live links), else its copy fails as changed.
    let Ok((metadata, directory)) = tree_file_metadata(&input.path) else {
        return Ok(false);
    };
    if !metadata.is_file()
        || metadata.size() != input.size
        || metadata.permissions().mode() & 0o7777 != input.mode
        || !modified_before_margin(&metadata, start)
        || !local_clock_device(metadata.dev(), &input.path)
    {
        return Ok(false);
    }
    let Ok((digest, metadata)) = hash_linked_file(&input.path, metadata) else {
        return Ok(false);
    };
    if digest != input.digest {
        return Ok(false);
    }
    staging_part(PART_LIVE_INSPECT, &mut clock);
    // A reused execution root's symlink with the source's path as its text
    // (reuse::reconcile) is the link made now.
    if !matches!(kept, Some(reuse::Placed::TreeLink(_))) {
        let target = execroot.join(destination);
        if let Some(parent) = target.parent() {
            ensure_directory(parent)?;
        }
        staging_part(PART_DIRECTORIES, &mut clock);
        let since = clock;
        staged_symlink(&input.path, &target).map_err(|e| io_error("cannot link", &target, e))?;
        sandbox_prof::add(sandbox_prof::LIVE, since);
        staging_part(PART_LIVE_LINK, &mut clock);
    }
    staged.push(StagedFile {
        destination: destination.to_path_buf(),
        blob: input.path.clone(),
        state: inode_state(&metadata),
        tree_link: Some(input.digest),
        ctime: (metadata.ctime(), metadata.ctime_nsec()),
        tree_directory: directory,
        live: true,
    });
    Ok(true)
}

/// Staging totals of this process, reported under `BAZEL_RS_TIMING`
/// ([`report_staging`]): calls of [`stage_inputs`], their summed wall time
/// (over all workers) in microseconds, and the files staged as links into
/// repository trees, as store blobs and as live source links.
static STAGING: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Summed microseconds of staging's parts ([`report_staging`]): the
/// directories, the repository tree links (link, inspection), the store
/// blobs (ensure, link, inspection), the inspection after the process and
/// the execution root's removal.
static STAGING_PARTS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
const PART_DIRECTORIES: usize = 0;
const PART_TREE_LINK: usize = 1;
const PART_TREE_INSPECT: usize = 2;
const PART_BLOB_ENSURE: usize = 3;
const PART_BLOB_LINK: usize = 4;
const PART_BLOB_INSPECT: usize = 5;
const PART_CHECK: usize = 6;
const PART_REMOVE: usize = 7;
const PART_RECONCILE: usize = 8;
/// Of a reused root's reconciliation: what staging places now (by
/// destination, and the directories above).
const PART_RECONCILE_PLAN: usize = 9;
/// Recording a staged root's directories (reuse::record).
const PART_RECORD: usize = 10;
/// Binding the staged repositories' names beside their trees
/// (sibling_names).
const PART_NAMES: usize = 11;
/// Live source links ([`stage_live_link`]): the inspection, the link.
const PART_LIVE_INSPECT: usize = 12;
const PART_LIVE_LINK: usize = 13;

/// Adds the time since `clock` to staging part `part`, and resets `clock`.
fn staging_part(part: usize, clock: &mut std::time::Instant) {
    let now = std::time::Instant::now();
    let micros = u64::try_from(now.duration_since(*clock).as_micros()).unwrap_or(u64::MAX);
    STAGING_PARTS[part].fetch_add(micros, Ordering::Relaxed);
    SPAWN_PARTS.with(|parts| parts.borrow_mut()[part] += micros);
    *clock = now;
}

thread_local! {
    /// This thread's [`STAGING_PARTS`] since the current spawn's staging
    /// began (sandbox_prof's `PERF-STAGE spawn` line).
    static SPAWN_PARTS: std::cell::RefCell<[u64; 14]> = const { std::cell::RefCell::new([0; 14]) };
}

/// This thread's per-spawn profile ([`SPAWN_PARTS`], sandbox_prof's), taken
/// (a staging helper's, [`run_file_jobs`]).
fn take_spawn_parts() -> ([u64; 14], sandbox_prof::Parts) {
    (
        SPAWN_PARTS.with(|parts| std::mem::take(&mut *parts.borrow_mut())),
        sandbox_prof::take_spawn(),
    )
}

/// Adds a helper's [`take_spawn_parts`] to this thread's.
fn merge_spawn_parts((staging, prof): ([u64; 14], sandbox_prof::Parts)) {
    SPAWN_PARTS.with(|parts| {
        for (sum, part) in parts.borrow_mut().iter_mut().zip(staging) {
            *sum += part;
        }
    });
    sandbox_prof::merge_spawn(prof);
}

/// The names of [`STAGING_PARTS`] (`PERF-STAGE spawn`).
const STAGING_PART_NAMES: [&str; 14] = [
    "directories",
    "tree_link",
    "tree_inspect",
    "blob_ensure",
    "blob_link",
    "blob_inspect",
    "check",
    "remove",
    "reconcile",
    "plan",
    "record",
    "names",
    "live_inspect",
    "live_link",
];

/// The `PERF-STAGE staging` line when `BAZEL_RS_TIMING` is set: what input
/// staging (actions and tests) cost this process.
pub fn report_staging() {
    if !crate::diagnostic_switch(std::env::var_os("BAZEL_RS_TIMING")) {
        return;
    }
    let [calls, micros, links, blobs, live] = STAGING.each_ref().map(|n| n.load(Ordering::Relaxed));
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-STAGE staging {:.3}s calls={calls} tree_links={links} (verified before: {}) blobs={blobs} live_links={live} on_helpers={}",
        micros as f64 / 1e6,
        TREE_VERIFIED_HITS.load(Ordering::Relaxed),
        PARALLEL_STAGINGS.load(Ordering::Relaxed)
    ));
    let [reused, kept, removed] = reuse::COUNTS.each_ref().map(|n| n.load(Ordering::Relaxed));
    let [empty, failed, refused, entries] =
        reuse::MISSES.each_ref().map(|n| n.load(Ordering::Relaxed));
    let [directories, trusted] = reuse::DIRECTORIES
        .each_ref()
        .map(|n| n.load(Ordering::Relaxed));
    let listed = reuse::LISTED.load(Ordering::Relaxed);
    let [subtrees, works, background, drained] =
        trash::COUNTS.each_ref().map(|n| n.load(Ordering::Relaxed));
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-STAGE reuse roots={reused} kept={kept} removed={removed} directories={directories} trusted={trusted} listed={listed} misses: empty={empty} reconcile={failed} put_refused={refused} put_entries={entries} trash: subtrees={subtrees} work={works} background={background} drained={drained}"
    ));
    let parts = STAGING_PARTS
        .each_ref()
        .map(|n| n.load(Ordering::Relaxed) as f64 / 1e6);
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-STAGE parts directories={:.3}s tree_link={:.3}s tree_inspect={:.3}s blob_ensure={:.3}s blob_link={:.3}s blob_inspect={:.3}s check={:.3}s remove={:.3}s reconcile={:.3}s (plan={:.3}s) record={:.3}s names={:.3}s (bound {}, not persisted after a rebind {}) live_inspect={:.3}s live_link={:.3}s",
        parts[0],
        parts[1],
        parts[2],
        parts[3],
        parts[4],
        parts[5],
        parts[6],
        parts[7],
        parts[8],
        parts[9],
        parts[10],
        parts[11],
        sibling_names::BOUND.load(Ordering::Relaxed),
        sibling_names::REBOUND.load(Ordering::Relaxed),
        parts[12],
        parts[13],
    ));
    let [
        spawns,
        files,
        kept,
        links,
        trees,
        runfiles,
        fallbacks,
        micros,
    ] = local_execroot::COUNTS
        .each_ref()
        .map(|n| n.load(Ordering::Relaxed));
    crate::snapshot::diag::line_fmt(format_args!("{}", sandbox_prof::report()));
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-STAGE local-execroot {:.3}s spawns={spawns} files={files} kept={kept} links={links} trees={trees} runfiles={runfiles} fallbacks={fallbacks}",
        micros as f64 / 1e6,
    ));
    {
        use local_execroot::prof;
        let mut line = String::from("PERF-STAGE local-execroot-parts");
        for (index, name) in prof::NAMES.iter().enumerate() {
            let calls = prof::CALLS[index].load(Ordering::Relaxed);
            if calls > 0 {
                line.push_str(&format!(
                    " {name}={:.3}s/{calls}",
                    prof::MICROS[index].load(Ordering::Relaxed) as f64 / 1e6
                ));
            }
        }
        let extra = prof::EXTRA.each_ref().map(|n| n.load(Ordering::Relaxed));
        let (entries, bytes, tree_files) = local_execroot::state_footprint();
        line.push_str(&format!(
            " | tree_hit_files={} tree_slow_files={} runfile_entries={} siblings={} alias_trees={} alias_tree_files={} copies_created={} | state entries={entries} bytes={bytes} tree_files={tree_files}",
            extra[0], extra[1], extra[2], extra[3], extra[4], extra[5], COPIES_CREATED.load(Ordering::Relaxed)
        ));
        crate::snapshot::diag::line_fmt(format_args!("{line}"));
    }
    let [setup, prepare, lock, check, hits, misses] =
        CHECKS.each_ref().map(|n| n.load(Ordering::Relaxed));
    let [stamped, walked, written] = tree_stamps::COUNTS
        .each_ref()
        .map(|n| n.load(Ordering::Relaxed));
    let seconds = |micros: u64| micros as f64 / 1e6;
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-STAGE cache-check setup={:.3}s prepare={:.3}s lock={:.3}s validate={:.3}s hits={hits} misses={misses} trees: stamped={stamped} walked={walked} stamps_written={written}",
        seconds(setup),
        seconds(prepare),
        seconds(lock),
        seconds(check),
    ));
}

/// The staged files from which a sandboxed spawn gets a `PERF-STAGE spawn`
/// line under `BAZEL_RS_TIMING` (`BAZEL_RS_STAGE_TRACE_MIN`, default 2000).
fn spawn_line_minimum() -> usize {
    static MINIMUM: OnceLock<usize> = OnceLock::new();
    *MINIMUM.get_or_init(|| {
        std::env::var("BAZEL_RS_STAGE_TRACE_MIN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2000)
    })
}

/// Summed wall time (microseconds, over all workers) of an action's cache
/// check, reported under `BAZEL_RS_TIMING` ([`report_staging`]): setting
/// up the cache directories, computing the key ([`prepare`]), taking the
/// entry's lock, validating the entry ([`cache_valid`]); then the number
/// of hits and misses.
static CHECKS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn count_check(slot: usize, clock: &mut std::time::Instant) {
    let now = std::time::Instant::now();
    CHECKS[slot].fetch_add(
        u64::try_from(now.duration_since(*clock).as_micros()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    *clock = now;
}

/// Stage one input file at `destination`: a file of a published repository
/// tree as a link to it ([`stage_tree_link`]), any other file as its store
/// blob's hardlink ([`stage_blob`]).
#[allow(clippy::too_many_arguments)]
fn stage_input_file<'a>(
    cas: &Path,
    root: &Path,
    input: &'a Input,
    execroot: &Path,
    destination: &Path,
    staged: &mut Vec<StagedFile>,
    distinct: &mut DistinctInodes<'a>,
    kept: Option<&reuse::Kept>,
    live: Option<&[PathBuf]>,
) -> Result<(), String> {
    let job = plan_input_file(
        cas,
        root,
        input,
        execroot,
        destination,
        distinct,
        kept,
        live,
    )?;
    staged.push(run_file_job(cas, root, input, execroot, destination, job)?);
    Ok(())
}

/// How [`stage_input_file`] stages one file, decided in the inputs' order
/// ([`plan_input_file`]): what depends on the order — the distinct-inode
/// ordinal, whether a live source falls back to its blob — is settled
/// then; the rest ([`run_file_job`]) depends on nothing but the file.
enum FileJob<'k> {
    /// Staged already (a live source link).
    Staged(StagedFile),
    /// To be staged ([`run_pending`]).
    Pending(Pending<'k>),
}

/// The order-independent staging of one file ([`FileJob::Pending`]), with
/// a reused root's entry at its destination.
#[derive(Clone, Copy)]
enum Pending<'k> {
    /// A link to the repository tree file ([`stage_tree_link`]).
    Tree(Option<&'k reuse::Placed>),
    /// The store file of this distinct-inode ordinal ([`stage_blob`]).
    Blob(usize, Option<&'k reuse::Placed>),
}

/// The order-dependent part of [`stage_input_file`]: the kept entry, the
/// kind of staging, a live link (staged here: whether it falls back to the
/// blob decides the ordinals after it), the ordinal.
#[allow(clippy::too_many_arguments)]
fn plan_input_file<'a, 'k>(
    _cas: &Path,
    root: &Path,
    input: &'a Input,
    execroot: &Path,
    destination: &Path,
    distinct: &mut DistinctInodes<'a>,
    kept: Option<&'k reuse::Kept>,
    live: Option<&[PathBuf]>,
) -> Result<FileJob<'k>, String> {
    let since = std::time::Instant::now();
    let mut kept = kept.and_then(|kept| kept.get(destination));
    sandbox_prof::add(sandbox_prof::KEPT_LOOKUP, since);
    if repository_tree_file(root, &input.path) {
        STAGING[2].fetch_add(1, Ordering::Relaxed);
        return Ok(FileJob::Pending(Pending::Tree(kept)));
    }
    if live.is_some_and(|excluded| live_link_allowed(root, input, excluded)) {
        let mut staged = Vec::with_capacity(1);
        if stage_live_link(input, execroot, destination, &mut staged, kept)? {
            STAGING[4].fetch_add(1, Ordering::Relaxed);
            return Ok(FileJob::Staged(
                staged.pop().expect("a live link was staged"),
            ));
        }
        // The blob instead: a reused root's live link goes.
        if let Some(reuse::Placed::TreeLink(_)) = kept {
            let target = execroot.join(destination);
            staged_unlink(&target).map_err(|e| io_error("cannot remove", &target, e))?;
            kept = None;
        }
    }
    STAGING[3].fetch_add(1, Ordering::Relaxed);
    let clock = std::time::Instant::now();
    let ordinal = distinct.ordinal(input);
    sandbox_prof::add(sandbox_prof::DISTINCT, clock);
    Ok(FileJob::Pending(Pending::Blob(ordinal, kept)))
}

/// The rest of [`stage_input_file`] after [`plan_input_file`].
fn run_file_job(
    cas: &Path,
    root: &Path,
    input: &Input,
    execroot: &Path,
    destination: &Path,
    job: FileJob<'_>,
) -> Result<StagedFile, String> {
    match job {
        FileJob::Staged(staged) => Ok(staged),
        FileJob::Pending(pending) => run_pending(cas, root, input, execroot, destination, pending),
    }
}

/// Stage one file as `pending` says.
fn run_pending(
    cas: &Path,
    root: &Path,
    input: &Input,
    execroot: &Path,
    destination: &Path,
    pending: Pending<'_>,
) -> Result<StagedFile, String> {
    match pending {
        Pending::Tree(kept) => {
            let mut staged = Vec::with_capacity(1);
            stage_tree_link(input, execroot, destination, &mut staged, kept)?;
            Ok(staged.pop().expect("a tree link was staged"))
        }
        Pending::Blob(ordinal, kept) => {
            stage_blob(cas, root, input, execroot, destination, ordinal, kept)
        }
    }
}

/// Stagings run on helpers too ([`run_file_jobs`]; `PERF-STAGE staging`).
static PARALLEL_STAGINGS: AtomicU64 = AtomicU64::new(0);

/// The files of an execution root from which its staging runs on more
/// than one thread ([`run_file_jobs`]), per thread.
const STAGING_FILES_PER_THREAD: usize = 1000;
/// Threads at most for one staging, the calling thread included.
const STAGING_THREADS: usize = 8;
/// Files at least in one unit of a staging's work on helpers
/// ([`run_file_jobs`]), whole directories.
const STAGING_UNIT: usize = 64;

#[cfg(test)]
thread_local! {
    /// Test hook: [`STAGING_FILES_PER_THREAD`] for stagings on this thread.
    static STAGING_FILES_PER_THREAD_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The helpers wanted for staging `files` files: one more thread per
/// [`STAGING_FILES_PER_THREAD`], up to [`STAGING_THREADS`] in all;
/// `BAZEL_RS_PARALLEL_STAGING=0` stages on the calling thread alone.
fn staging_helpers(files: usize) -> usize {
    static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // snapshot-unrecorded: an execution switch; what an action sees is the same either way.
        std::env::var_os("BAZEL_RS_PARALLEL_STAGING").is_some_and(|value| value == "0")
    });
    if *OFF {
        return 0;
    }
    #[cfg(test)]
    let per_thread = STAGING_FILES_PER_THREAD_TEST
        .with(std::cell::Cell::get)
        .unwrap_or(STAGING_FILES_PER_THREAD);
    #[cfg(not(test))]
    let per_thread = STAGING_FILES_PER_THREAD;
    (files / per_thread.max(1))
        .min(STAGING_THREADS)
        .min(available_cores())
        .saturating_sub(1)
}

/// The files staging `inputs` places (tree and source directory files
/// included).
fn staged_file_count(inputs: &BTreeMap<PathBuf, Staged>) -> usize {
    inputs
        .values()
        .map(|input| match input {
            Staged::File(_) => 1,
            Staged::Tree(tree) => tree.files.len(),
            Staged::SourceDirectory(directory) => directory.files.len(),
            Staged::Symlink(_) => 0,
        })
        .sum()
}

/// Stage the planned `jobs` (in the inputs' order) on the calling thread
/// and the `taken` helpers (P12: a large spawn's thousands of links and
/// distinct copies each wait on the filesystem; the next.js build of
/// examples-frontend stages 18,000 files). Each thread takes the next
/// contiguous run of jobs (mostly files of the same directories), sets up
/// what a staging thread has (its directories' set, its tree directories,
/// the action's candidate directory) and stages them exactly as a
/// sequential staging would: the ordinals and fallbacks were decided in
/// order ([`plan_input_file`]), what remains depends on each file alone.
/// The staged files come back in the jobs' order, and the error returned is
/// exactly the one a sequential pass reports (the first failing job's, like
/// [`try_map_ordered`]): the lowest failing position found so far is kept
/// (`failed_at`), and only jobs after it are skipped, so every job before
/// the first failure runs. (Entries other than files — fileless trees,
/// source directories' directories and dangling links, unresolved
/// symlinks — are made in the planning pass before any file: a failure of
/// one of them is reported before a file's, whatever their order.)
fn run_file_jobs(
    cas: &Path,
    root: &Path,
    execroot: &Path,
    jobs: Vec<(&Input, PathBuf, FileJob<'_>)>,
    taken: &TakenHelpers<'_>,
) -> Result<Vec<StagedFile>, String> {
    let mut results: Vec<Option<Result<StagedFile, String>>> = Vec::with_capacity(jobs.len());
    let mut work: Vec<(&Input, PathBuf, Option<Pending<'_>>)> = Vec::with_capacity(jobs.len());
    for (input, destination, job) in jobs {
        match job {
            FileJob::Staged(staged) => {
                results.push(Some(Ok(staged)));
                work.push((input, destination, None));
            }
            FileJob::Pending(pending) => {
                results.push(None);
                work.push((input, destination, Some(pending)));
            }
        }
    }
    // Units of whole directories: the jobs of one parent directory (one
    // run in the inputs' order) go to one thread, consecutive small ones
    // together, so that two threads rarely make entries in one directory
    // (each entry made takes its directory's lock: splitting a directory's
    // thousands of files between threads made every link slower).
    let mut units: Vec<std::ops::Range<usize>> = Vec::new();
    let mut start = 0;
    for at in 1..=work.len() {
        let boundary = at == work.len()
            || (at - start >= STAGING_UNIT && work[at].1.parent() != work[at - 1].1.parent());
        if boundary {
            units.push(start..at);
            start = at;
        }
    }
    let runs = units.len();
    let next = std::sync::atomic::AtomicUsize::new(0);
    // The lowest position of a failed job so far (usize::MAX: none).
    let failed_at = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let candidates = CANDIDATE_DIRECTORY.with(|directory| {
        directory
            .borrow()
            .as_ref()
            .map(|candidates| candidates.path.clone())
    });
    let helper_number = std::sync::atomic::AtomicUsize::new(0);
    let stage = |helper: bool| {
        let _ensured = helper.then(|| EnsuredDirectories::enter_root(execroot));
        // Each helper writes its candidates into a directory of its own in
        // the work directory: entries made and removed in one directory
        // serialize (CandidateDirectory).
        let _candidates = helper.then(|| {
            let own = candidates.as_ref().and_then(|work| {
                let own = work.join(format!(
                    ".candidates-{}",
                    helper_number.fetch_add(1, Ordering::Relaxed)
                ));
                // (A real directory, never a link to one.)
                (fs::create_dir(&own).is_ok()
                    || fs::symlink_metadata(&own).is_ok_and(|metadata| metadata.is_dir()))
                .then_some(own)
            });
            CandidateDirectory::set(own.or_else(|| candidates.clone()))
        });
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= runs {
                break;
            }
            // Units are taken in order: once one starts after a failed
            // job, so do all the rest.
            if units[index].start > failed_at.load(Ordering::Relaxed) {
                break;
            }
            for at in units[index].clone() {
                if at > failed_at.load(Ordering::Relaxed) {
                    break;
                }
                let (input, destination, Some(pending)) = &work[at] else {
                    continue;
                };
                let result = run_pending(cas, root, input, execroot, destination, *pending);
                let error = result.is_err();
                done.push((at, result));
                if error {
                    failed_at.fetch_min(at, Ordering::Relaxed);
                    break;
                }
            }
        }
        (done, helper.then(take_spawn_parts))
    };
    std::thread::scope(|scope| {
        // A helper that cannot be started leaves its share to the others.
        let helpers: Vec<_> = (0..taken.count.get())
            .filter_map(|_| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, || stage(true))
                    .ok()
            })
            .collect();
        taken.give_back(taken.count.get() - helpers.len());
        let (mut done, _) = stage(false);
        for helper in helpers {
            let joined = helper.join();
            taken.give_back(1);
            match joined {
                Ok((more, parts)) => {
                    done.extend(more);
                    if let Some(parts) = parts {
                        merge_spawn_parts(parts);
                    }
                }
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        for (at, result) in done {
            results[at] = Some(result);
        }
    });
    // The first error in the jobs' order, else every file.
    if let Some(error) = results
        .iter_mut()
        .find_map(|result| result.take_if(|result| result.is_err()))
    {
        return Err(error.err().expect("an error"));
    }
    Ok(results
        .into_iter()
        .map(|result| {
            result
                .expect("every job ran")
                .expect("errors were returned above")
        })
        .collect())
}

/// Stage every input: files of published repository trees as links to
/// them ([`stage_tree_link`]), as Bazel's runfiles trees and symlinked
/// sandboxes present `external/<repo>` files; every other file as a store
/// hardlink, one inode per distinct artifact ([`DistinctInodes`]); tree
/// directories as real (writable) directories holding their
/// files staged so (a sandboxed spawn's: see [`stage_inputs_kept`]). A
/// source directory is staged like a tree, its dangling symlinks as
/// symlinks with their link text (docs/SOURCE_DIRECTORIES.md).
fn stage_inputs(
    cas: &Path,
    root: &Path,
    inputs: &BTreeMap<PathBuf, Staged>,
    execroot: &Path,
    live_sources: Option<&[PathBuf]>,
) -> Result<Staging, String> {
    stage_inputs_kept(
        cas,
        root,
        inputs,
        execroot,
        None,
        false,
        false,
        live_sources,
    )
}

/// [`stage_inputs`] into a reused execution root holding `kept`
/// (reuse::reconcile). `link_source_directories`: a sandboxed spawn's
/// source directory input is a symlink to the directory, as genuine's
/// sandboxes stage it (SandboxHelpers.processInputFiles,
/// SymlinkedSandboxedSpawn; docs/SOURCE_DIRECTORIES.md "Staging"), so the
/// spawn sees its links as they are (B40: bazel_lib's copy_to_directory
/// does not descend a directory symlink); the directory is read again
/// after the spawn ([`check_linked_source_directories`]).
/// `sandboxed_trees`: a sandboxed spawn's tree inputs as genuine's
/// sandboxes present them (B105, [`stage_sandboxed_tree`]).
#[allow(clippy::too_many_arguments)]
fn stage_inputs_kept(
    cas: &Path,
    root: &Path,
    inputs: &BTreeMap<PathBuf, Staged>,
    execroot: &Path,
    kept: Option<&reuse::Kept>,
    link_source_directories: bool,
    sandboxed_trees: bool,
    live_sources: Option<&[PathBuf]>,
) -> Result<Staging, String> {
    let clock = std::time::Instant::now();
    let staged = stage_inputs_untimed(
        cas,
        root,
        inputs,
        execroot,
        kept,
        (link_source_directories, sandboxed_trees),
        live_sources,
    );
    STAGING[0].fetch_add(1, Ordering::Relaxed);
    STAGING[1].fetch_add(
        u64::try_from(clock.elapsed().as_micros()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    staged
}

/// A non-sandboxed persistent worker's working directory: besides the
/// spawn's inputs, every other output the inputs' producing actions wrote
/// (B51). Genuine runs such a worker in the shared execution root
/// (WorkerSpawnRunner: no WorkerExecRoot unless sandboxed), where every
/// output of every action already run is present; a tool reading a file
/// it was not given (rules_kotlin's JdepsMerge reads the `-kt.jar` the
/// jdeps it merges names, a sibling output of that jdeps' compile) finds
/// it there. The producers of the inputs have all run, so their outputs
/// are what that shared root holds for certain; outputs of actions this
/// spawn does not depend on are not staged (they may or may not have run
/// in genuine's build either). Never part of the action key; an output
/// already staged (an input) is kept, and an output only in the remote
/// cache stays there.
fn stage_producer_siblings(
    root: &Path,
    inputs: &BTreeMap<PathBuf, Staged>,
    execroot: &Path,
) -> Result<(), String> {
    let entries: std::collections::BTreeSet<PathBuf> = inputs
        .values()
        .filter_map(|input| match input {
            Staged::File(input) => action_entry(root, &input.path),
            _ => None,
        })
        .collect();
    fn walk(from: &Path, to: &Path) -> Result<(), String> {
        let Ok(listing) = fs::read_dir(from) else {
            return Ok(());
        };
        for entry in listing.flatten() {
            let source = entry.path();
            let destination = to.join(entry.file_name());
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                walk(&source, &destination)?;
                continue;
            }
            if fs::symlink_metadata(&destination).is_ok() {
                continue;
            }
            ensure_directory(to)?;
            if kind.is_symlink() {
                if let Ok(target) = fs::read_link(&source) {
                    std::os::unix::fs::symlink(&target, &destination)
                        .map_err(|e| io_error("cannot stage output", &destination, e))?;
                }
            } else if fs::hard_link(&source, &destination).is_err() {
                fs::copy(&source, &destination)
                    .map_err(|e| io_error("cannot stage output", &destination, e))?;
            }
        }
        Ok(())
    }
    for entry in entries {
        walk(&entry.join("outputs"), execroot)?;
    }
    Ok(())
}

fn stage_inputs_untimed(
    cas: &Path,
    root: &Path,
    inputs: &BTreeMap<PathBuf, Staged>,
    execroot: &Path,
    kept: Option<&reuse::Kept>,
    (link_source_directories, sandboxed_trees): (bool, bool),
    live_sources: Option<&[PathBuf]>,
) -> Result<Staging, String> {
    let _ensured = EnsuredDirectories::enter_root(execroot);
    // A large staging runs its files on helpers too (run_file_jobs): they
    // are planned here, in order, and staged after the walk.
    let wanted = staging_helpers(staged_file_count(inputs));
    let taken = TakenHelpers {
        budget: helper_budget(),
        count: std::cell::Cell::new(if wanted == 0 {
            0
        } else {
            helper_budget().take(wanted)
        }),
    };
    let deferred = taken.count.get() > 0;
    if deferred {
        PARALLEL_STAGINGS.fetch_add(1, Ordering::Relaxed);
    }
    let mut staged = Vec::new();
    let mut jobs = Vec::new();
    let mut distinct = DistinctInodes::default();
    let mut stage_one = |input, destination: &Path, live| -> Result<(), String> {
        if deferred {
            let job = plan_input_file(
                cas,
                root,
                input,
                execroot,
                destination,
                &mut distinct,
                kept,
                live,
            )?;
            jobs.push((input, destination.to_path_buf(), job));
            Ok(())
        } else {
            stage_input_file(
                cas,
                root,
                input,
                execroot,
                destination,
                &mut staged,
                &mut distinct,
                kept,
                live,
            )
        }
    };
    for (name, input) in inputs {
        match input {
            Staged::File(input) => {
                let since = std::time::Instant::now();
                materialize(cas, root, &input.path)?;
                sandbox_prof::add(sandbox_prof::MATERIALIZE, since);
                stage_one(input, name, live_sources)?;
            }
            Staged::Tree(tree) if sandboxed_trees && tree.files.is_empty() => {
                stage_sandboxed_tree(&execroot.join(name), tree)?;
            }
            Staged::Tree(tree) => {
                // A sandboxed spawn's tree: only the files and the
                // directories above them (B105, [`stage_sandboxed_tree`]).
                if !sandboxed_trees {
                    ensure_directory(&execroot.join(name))?;
                    for directory in &tree.directories {
                        ensure_directory(&execroot.join(name).join(directory))?;
                    }
                }
                for (file, input) in &tree.files {
                    stage_one(input, &name.join(file), live_sources)?;
                }
            }
            Staged::SourceDirectory(directory) if link_source_directories => {
                let path = execroot.join(name);
                if let Some(parent) = path.parent() {
                    ensure_directory(parent)?;
                }
                staged_symlink(&directory.root, &path)
                    .map_err(|e| io_error("cannot create symbolic link", &path, e))?;
            }
            Staged::SourceDirectory(directory) => {
                ensure_directory(&execroot.join(name))?;
                for child in &directory.directories {
                    ensure_directory(&execroot.join(name).join(child))?;
                }
                for (file, input) in &directory.files {
                    let destination = name.join(file);
                    // Blobs: the files of a real directory, as genuine's
                    // execroot shows the source directory (regular files
                    // and its links; tests/source_directories.rs
                    // `view_local`), not links to each file.
                    stage_one(input, &destination, None)?;
                }
                for (link, target) in &directory.dangling {
                    let path = execroot.join(name).join(link);
                    staged_symlink(target, &path)
                        .map_err(|e| io_error("cannot create symbolic link", &path, e))?;
                }
            }
            // SandboxHelpers.processInputFiles: an unresolved symlink input
            // is a symlink with its literal text (SandboxInputs.symlinks);
            // unsandboxed, the execution root holds the artifact itself.
            Staged::Symlink(text) => {
                let path = execroot.join(name);
                if let Some(parent) = path.parent() {
                    ensure_directory(parent)?;
                }
                staged_symlink(text, &path)
                    .map_err(|e| io_error("cannot create symbolic link", &path, e))?;
            }
        }
    }
    if deferred {
        staged = run_file_jobs(cas, root, execroot, jobs, &taken)?;
    }
    drop(taken);
    // Every repository staged as tree links by its canonical name beside
    // the trees, as genuine's `<output_base>/external/<name>` is beside a
    // repository file's resolved path (docs/REPOSITORY_SIBLING_NAMES.md).
    let mut clock = std::time::Instant::now();
    let names = sibling_names::bind_staged(root, &staged);
    staging_part(PART_NAMES, &mut clock);
    Ok(Staging {
        files: staged,
        names,
        ..Staging::default()
    })
}

/// A sandboxed spawn's tree input without files (B105; with files, the
/// tree is staged as its files, whose parents are created as for any input
/// file). Genuine's SpawnInputExpander (exec/SpawnInputExpander.java:
/// 159-190) expands a tree input into its files: TreeArtifactValue holds
/// no directories (ActionOutputMetadataStore.java:273-274), and the
/// sandboxes create only the files' parent directories (SandboxHelpers
/// .populateInputsAndDirsToCreate, :484-506, with mkdir 0777 under the
/// umask), so the sandbox holds no empty directory of a tree. A tree
/// without files is kept as the tree artifact itself
/// (`keepEmptyTreeArtifacts`), and its sandbox entry is a symlink to the
/// published tree (SymlinkedSandboxedSpawn.copyFile), whose directories are
/// read-only (0555, OutputPermissions.READONLY): writes into it fail.
///
/// Native stages a private copy of that tree here: its directories, with
/// the published tree's mode 0555. The spawn sees the same modes and
/// entries and is denied the same writes; `lstat`, `readlink` and
/// `realpath` show a directory where genuine shows a link
/// (docs/TREE_SYMLINKS.md). A link to the published tree would let a spawn
/// running as root (which ignores the modes) write into the cache's
/// published tree, which other actions and workspaces reuse and nothing
/// checks after the spawn; a root spawn writes only this copy. Reuse
/// (reuse::reconcile) removes it like any directory no input file needs.
fn stage_sandboxed_tree(path: &Path, tree: &Tree) -> Result<(), String> {
    stage_fileless_tree(path, &tree.directories)
}

/// A tree without files at `path` (absent): its `directories` (relative to
/// it), all with the published tree's mode 0555 ([`stage_sandboxed_tree`];
/// a test's runfiles, crate::test_runner).
pub(crate) fn stage_fileless_tree<'a>(
    path: &Path,
    directories: impl IntoIterator<Item = &'a PathBuf> + Copy,
) -> Result<(), String> {
    ensure_directory(path)?;
    for directory in directories {
        ensure_directory(&path.join(directory))?;
    }
    for directory in directories
        .into_iter()
        .map(|directory| path.join(directory))
        .chain(std::iter::once(path.to_path_buf()))
    {
        fs::set_permissions(&directory, fs::Permissions::from_mode(TREE_ROOT_MODE))
            .map_err(|e| io_error("cannot seal tree directory", &directory, e))?;
    }
    Ok(())
}

/// After a sandboxed spawn that saw its source directory inputs through
/// symlinks ([`stage_inputs_kept`]): each must still hold what the key
/// took, read again in full (not from the per-process memo), like a test's
/// live sources (LiveInput::unchanged); a change while the spawn ran fails
/// it, so no result is stored for content it did not see.
fn check_linked_source_directories(
    inputs: &BTreeMap<PathBuf, Staged>,
    cache: Option<&Path>,
) -> Result<(), String> {
    for (name, input) in inputs {
        let Staged::SourceDirectory(directory) = input else {
            continue;
        };
        let unchanged = read_source_directory(&directory.root, cache).is_ok_and(|now| {
            now.files == directory.files
                && now.directories == directory.directories
                && now.dangling == directory.dangling
        });
        if !unchanged {
            return Err(format!(
                "source directory {} changed while it was being staged",
                name.display()
            ));
        }
    }
    Ok(())
}

/// After a process ran: every staged inode (reached through its execution
/// root path, or the store when the process replaced that path) must be
/// unchanged. A damaged blob is removed so no later action stages it. A
/// link into a repository tree is judged by the tree's file alone (the
/// link in the execution root is the process's own to replace): the same
/// inode must be unchanged, and another inode at that path or none — a
/// file renamed over it, a removal — counts as modified as well, unless it
/// is a regular file that still holds the keyed content and mode (another
/// process's republication of the same tree identity replaces every file
/// by identical bytes and modes).
fn check_staged(staged: &[StagedFile], execroot: &Path) -> Result<(), String> {
    let mut clock = std::time::Instant::now();
    let modified = staged_modifications(staged, execroot);
    sandbox_prof::add_micros(
        sandbox_prof::CHECK_FILES,
        u64::try_from(clock.elapsed().as_micros()).unwrap_or(u64::MAX),
        staged.len() as u64,
    );
    staging_part(PART_CHECK, &mut clock);
    modified_inputs(
        modified
            .into_iter()
            .map(|index| staged[index].destination.display().to_string()),
    )
}

/// [`check_staged`] of a staging with placed trees (the persistent
/// execution root's): each tree's files after the staged files before it,
/// in the inputs' order.
fn check_staging(staging: &Staging, execroot: &Path) -> Result<(), String> {
    if staging.trees.is_empty() {
        return check_staged(&staging.files, execroot);
    }
    let mut clock = std::time::Instant::now();
    let mut modified: Vec<((usize, usize, usize), String)> =
        staged_modifications(&staging.files, execroot)
            .into_iter()
            .map(|index| {
                (
                    (index, 1, 0),
                    staging.files[index].destination.display().to_string(),
                )
            })
            .collect();
    for (at, tree) in staging.trees.iter().enumerate() {
        for (order, path) in tree.modifications(execroot).into_iter().enumerate() {
            modified.push((
                (tree.position, 0, (at << 32) | order),
                tree.name.join(path).display().to_string(),
            ));
        }
    }
    staging_part(PART_CHECK, &mut clock);
    modified.sort_by_key(|(key, _)| *key);
    modified_inputs(modified.into_iter().map(|(_, path)| path))
}

/// The check's verdict on the modified inputs (their destinations).
fn modified_inputs(modified: impl Iterator<Item = String>) -> Result<(), String> {
    let messages: Vec<String> = modified
        .map(|path| format!("input dependency {path} was modified during execution."))
        .collect();
    if messages.is_empty() {
        Ok(())
    } else {
        // LinuxSandboxedSpawnRunner.java:507-510.
        Err(messages.join("\n"))
    }
}

/// The staged files that were modified (their indices, in order), each
/// changed blob removed.
fn staged_modifications(staged: &[StagedFile], execroot: &Path) -> Vec<usize> {
    let mut modified = Vec::new();
    // The execution root's directories, opened once each relative to it:
    // `lstat` of an input's destination through its directory is the same
    // as through the whole path (the directories resolved alike, the last
    // component not followed) without walking the cache's directories,
    // which every job shares, for every input.
    let root = crate::platform::open_lstat_directory(rustix::fs::CWD, execroot).ok();
    // (The inputs are staged in path order: one directory after another.)
    let mut last: Option<(PathBuf, Option<std::os::fd::OwnedFd>)> = None;
    // Whether each tree directory opened at staging (by address) is still
    // the directory at its path ([`TreeDirectory::current`]).
    let mut current_directories: FxHashMap<usize, bool> = FxHashMap::default();
    let mut destination_state = |destination: &Path, inode: u64| -> Option<InodeState> {
        let metadata = match (&root, destination.parent(), destination.file_name()) {
            (Some(root), Some(parent), Some(name)) => {
                if last.as_ref().is_none_or(|(known, _)| known != parent) {
                    let opened = if parent.as_os_str().is_empty() {
                        rustix::io::dup(root).ok()
                    } else {
                        crate::platform::open_lstat_directory(root, parent).ok()
                    };
                    last = Some((parent.to_path_buf(), opened));
                }
                match last.as_ref().and_then(|(_, directory)| directory.as_ref()) {
                    Some(directory) => {
                        rustix::fs::statat(directory, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                            .ok()
                    }
                    None => rustix::fs::lstat(execroot.join(destination)).ok(),
                }
            }
            _ => rustix::fs::lstat(execroot.join(destination)).ok(),
        };
        metadata
            .map(|stat| stat_inode_state(&stat).0)
            .filter(|state| state.inode == inode)
    };
    for (index, file) in staged.iter().enumerate() {
        let state = |path: &Path| {
            fs::symlink_metadata(path)
                .ok()
                .map(|metadata| inode_state(&metadata))
                .filter(|state| state.inode == file.state.inode)
        };
        // A directory opened at staging still at its path (checked once per
        // directory), else the file by its path.
        let directory = file.tree_directory.as_ref().filter(|directory| {
            *current_directories
                .entry(Arc::as_ptr(directory) as usize)
                .or_insert_with(|| directory.current())
        });
        let changed = match file.tree_link {
            // The same inode in the staged state with the staged change
            // time is unchanged; another state of it is a modification; a
            // change time alone (a tool hardlinked the file) or another
            // file at the path (a republished tree) must still hold the
            // keyed content. Either way the file is verified anew when it
            // is staged next ([`verified_tree_files`]). A live source must
            // still be the staged inode ([`StagedFile::live`]).
            Some(digest) => match match directory {
                Some(directory) => tree_file_state_at(directory, &file.blob),
                None => tree_file_state(&file.blob),
            }
            .filter(|(state, _)| state.inode == file.state.inode)
            {
                Some((current, ctime)) if current == file.state && ctime == file.ctime => false,
                Some((current, _)) if current != file.state => {
                    forget_tree_file(&file.blob);
                    true
                }
                None if file.live => true,
                _ => {
                    forget_tree_file(&file.blob);
                    !holds_keyed(&file.blob, digest, file.state.mode)
                }
            },
            None => {
                let current = destination_state(&file.destination, file.state.inode)
                    .or_else(|| state(&file.blob));
                let changed = current.is_some_and(|current| current != file.state);
                if changed && state(&file.blob).is_some() {
                    forget_produced(&file.blob);
                    let _ = fs::remove_file(&file.blob);
                    sandbox_prof::count(sandbox_prof::CHECK_BLOBS_REMOVED, 1);
                }
                changed
            }
        };
        if changed {
            modified.push(index);
        }
    }
    modified
}

/// The state and change time of the tree file `path` in its directory
/// opened at staging: one `lstat` relative to it.
fn tree_file_state_at(directory: &TreeDirectory, path: &Path) -> Option<(InodeState, (i64, i64))> {
    let name = path.file_name()?;
    rustix::fs::statat(&directory.fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .map(|stat| stat_inode_state(&stat))
}

/// [`tree_file_state_at`] by path.
fn tree_file_state(path: &Path) -> Option<(InodeState, (i64, i64))> {
    rustix::fs::lstat(path)
        .ok()
        .map(|stat| stat_inode_state(&stat))
}

/// [`inode_state`] and the change time of a `stat`.
#[cfg_attr(not(target_os = "linux"), allow(clippy::useless_conversion))]
fn stat_inode_state(stat: &rustix::fs::Stat) -> (InodeState, (i64, i64)) {
    (
        InodeState {
            inode: stat.st_ino,
            size: u64::try_from(stat.st_size).unwrap_or(u64::MAX),
            mtime: (
                stat.st_mtime,
                i64::try_from(stat.st_mtime_nsec).unwrap_or(i64::MAX),
            ),
            mode: crate::platform::stat_mode(stat) & 0o7777,
        },
        (
            stat.st_ctime,
            i64::try_from(stat.st_ctime_nsec).unwrap_or(i64::MAX),
        ),
    )
}

/// Whether `path` is a regular file with permission bits `mode` whose
/// content is `digest`, hashed by its change-time key like a tree link's
/// file at staging ([`stage_tree_link`]).
fn holds_keyed(path: &Path, digest: Sha256Digest, mode: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.permissions().mode() & 0o7777 == mode
            && hash_linked_file(path, metadata).is_ok_and(|(found, _)| found == digest)
    })
}

/// Publish an execution-root output file as `target`: normalized to
/// OUTPUT_MODE (OutputPermissions.READONLY) and linked to its store blob, so
/// identical outputs share one inode. A failed hardlink falls back to a
/// rename (SandboxHelpers.moveOutputs, :178-236), then a copy.
fn publish_file(cas: &Path, root: &Path, source: &Path, target: &Path) -> Result<Input, String> {
    // The execution root is the process's: always checked in full.
    regular_file(source, None)?;
    let metadata =
        fs::symlink_metadata(source).map_err(|e| io_error("cannot inspect", source, e))?;
    unshare_output(source, &metadata)?;
    set_mode(source, OUTPUT_MODE)?;
    let metadata =
        fs::symlink_metadata(source).map_err(|e| io_error("cannot inspect", source, e))?;
    let (input, state) = read_regular_state(source, metadata, true, true)?;
    if let Some(parent) = target.parent() {
        ensure_directory(parent)?;
    }
    let blob = ensure_blob_hashed(cas, &input, root, Some(state))?;
    if hard_link(&blob, target).is_ok() || rename_output(source, target).is_ok() {
        count_link(true);
    } else {
        link_ensured_blob(cas, root, &input, target, OUTPUT_MODE)?;
    }
    Ok(input)
}

/// Publish an execution-root tree output, read by [`read_tree`]
/// ([`TreeRead::Output`]) while its execution root was intact, as `target`
/// by renaming it, then replace each file by its store blob's inode and make
/// directories read-only deepest first, the root TREE_ROOT_MODE (whatever
/// modes the action left them in: the walk made every directory writable
/// for its owner, B112). A symlink
/// in the tree is replaced by what it resolved to ([`materialize_links`]):
/// genuine keeps the links in its one output tree, where a relative link
/// resolves as it did in the execution root, but a native output lives in
/// its action's own cache entry, where it would not (docs/TREE_SYMLINKS.md).
fn publish_tree(
    cas: &Path,
    root: &Path,
    source: &Path,
    target: &Path,
    read: ReadTree,
) -> Result<Tree, String> {
    let ReadTree {
        tree,
        linked,
        states,
    } = read;
    if let Some(parent) = target.parent() {
        ensure_directory(parent)?;
    }
    // A root without write permission cannot move to another parent
    // (rename(2) rewrites its `..`; B112): the walk made it writable for
    // its owner ([`walk_tree`]); should anything have taken that away
    // since, or the action left the tree's parent read-only, they are
    // made so ([`rename_output`]). Sealed below.
    rename_output(source, target).map_err(|e| io_error("cannot publish tree", target, e))?;
    count_link(true);
    if !tree.links.is_empty() {
        materialize_links(target, &tree, &linked, &|name| {
            let input = tree.files.get(name).ok_or("no such tree file")?;
            ensure_blob(cas, input, root)
        })?;
    }
    for (name, input) in &tree.files {
        if through_link(&tree.links, name) {
            continue;
        }
        let path = target.join(name);
        let input = Input {
            path: path.clone(),
            ..input.clone()
        };
        // Renamed with its tree: still the inode in the state it was read in.
        let blob = ensure_blob_hashed(cas, &input, root, states.get(name).copied())?;
        let same = |a: &Path, b: &Path| -> bool {
            match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
                (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
                _ => false,
            }
        };
        if !same(&blob, &path) {
            let parent = path.parent().unwrap_or(target);
            let replacement = temporary(parent, "tree");
            // (A directory the action left read-only was made writable by
            // the walk; made so again should the link be refused, B112.)
            let linked = hard_link(&blob, &replacement).is_ok()
                || (owner_writable_directory(parent).is_ok()
                    && hard_link(&blob, &replacement).is_ok());
            if linked {
                fs::rename(&replacement, &path)
                    .map_err(|e| io_error("cannot publish tree entry", &path, e))?;
            }
        }
    }
    let mut directories: Vec<&PathBuf> = tree.directories.iter().collect();
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        set_mode(&target.join(directory), OUTPUT_MODE)?;
    }
    set_mode(target, TREE_ROOT_MODE)?;
    Ok(tree)
}

/// A tree output read before anything of its action is published
/// ([`TreeRead::Output`]), with the store blobs of the files its links led
/// to (name, blob, blob mode: the target's executable bits, as genuine shows
/// the target's mode through the link), ensured while every link still
/// resolves (a link can lead into another output, which publication moves),
/// and the state each of its own (normalized) files was read in
/// ([`read_walked`], for [`ensure_blob_hashed`]).
struct ReadTree {
    tree: Tree,
    linked: Vec<(PathBuf, PathBuf, u32)>,
    states: BTreeMap<PathBuf, FileKey>,
}

fn read_output_tree(
    cas: &Path,
    root: &Path,
    tree: Tree,
    states: BTreeMap<PathBuf, FileKey>,
) -> Result<ReadTree, String> {
    let mut linked = Vec::new();
    for (name, input) in &tree.files {
        if through_link(&tree.links, name) {
            let blob = ensure_blob(cas, input, root)?;
            // Linked into the published tree only later: marked, so that
            // a concurrent collection keeps it (docs/CACHE_GC.md).
            crate::cache_gc::note_blob_used(&blob);
            linked.push((name.clone(), blob, blob_mode(input)));
        }
    }
    Ok(ReadTree {
        tree,
        linked,
        states,
    })
}

/// Replace the symlinks of a tree just published at `target` by what they
/// resolved to: a file by its blob ([`ReadTree::linked`]), a directory by a
/// real directory holding what was found below the link. Directories no
/// link leads to are made writable first (an action can leave one
/// read-only; [`publish_tree`] makes every directory OUTPUT_MODE
/// afterwards); nothing is changed through a link.
/// `ensure` gives the blob of a linked file again when the one read before
/// vanished (a concurrent collection removes unlinked blobs).
fn materialize_links(
    target: &Path,
    tree: &Tree,
    linked: &[(PathBuf, PathBuf, u32)],
    ensure: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> Result<(), String> {
    set_mode(target, 0o755)?;
    for directory in &tree.directories {
        if !through_link(&tree.links, directory) {
            set_mode(&target.join(directory), 0o755)?;
        }
    }
    for link in &tree.links {
        // Only the outermost links: one below a linked directory is gone
        // with it.
        if link
            .parent()
            .is_some_and(|parent| through_link(&tree.links, parent))
        {
            continue;
        }
        let path = target.join(link);
        fs::remove_file(&path).map_err(|e| io_error("cannot replace symlink", &path, e))?;
    }
    // Component order: a directory before the directories below it.
    for directory in &tree.directories {
        if through_link(&tree.links, directory) {
            let path = target.join(directory);
            fs::create_dir(&path).map_err(|e| io_error("cannot create directory", &path, e))?;
        }
    }
    for (name, blob, mode) in linked {
        let destination = target.join(name);
        match link_or_copy_detail(blob, &destination, *mode) {
            Ok(()) => {}
            Err(LinkFailure::BlobMissing(_)) => {
                link_or_copy(&ensure(name)?, &destination, *mode)?;
            }
            Err(LinkFailure::Other(error)) => return Err(error),
        }
    }
    Ok(())
}

fn tree_manifest(tree: &Tree) -> TreeManifest {
    TreeManifest {
        files: tree
            .files
            .iter()
            .map(|(name, input)| (hex(name.as_os_str().as_bytes()), input.digest.hex()))
            .collect(),
        directories: tree
            .directories
            .iter()
            .map(|name| hex(name.as_os_str().as_bytes()))
            .collect(),
        modes: tree
            .files
            .iter()
            .filter(|(_, input)| blob_mode(input) != OUTPUT_MODE)
            .map(|(name, input)| (hex(name.as_os_str().as_bytes()), blob_mode(input)))
            .collect(),
    }
}

/// A published tree (or a symlink output's target tree) with completed-tree
/// permissions and the manifest's contents: every file exactly its blob's
/// mode (OUTPUT_MODE, or the manifest's mode of a file a link led to),
/// every directory OUTPUT_MODE.
fn tree_valid(path: &Path, expected: &TreeManifest, root: &Path) -> Result<Option<Tree>, String> {
    if real_directory(path, Some(root))?.permissions().mode() & 0o7777 != TREE_ROOT_MODE {
        return Ok(None);
    }
    let mode = if published_output(Some(root), path) {
        TreeRead::Published
    } else {
        TreeRead::Input
    };
    let tree = read_tree(path, Some(root), mode)?;
    if tree_manifest(&tree) != *expected
        || tree
            .files
            .values()
            .any(|input| input.mode != blob_mode(input))
    {
        return Ok(None);
    }
    for directory in &tree.directories {
        let mode = fs::symlink_metadata(path.join(directory))
            .map_err(|e| e.to_string())?
            .permissions()
            .mode();
        if mode & 0o7777 != OUTPUT_MODE {
            return Ok(None);
        }
    }
    Ok(Some(tree))
}

/// Tree outputs' listings by output name.
type Listings = BTreeMap<PathBuf, Vec<PathBuf>>;

/// The tree listings of a valid cache entry, and whether its tree stamps
/// changed (crate::action::tree_stamps; recorded only when
/// `write_stamps`: the caller holds the entry's lock). Every validated
/// published tree (also a symlink output's target tree) seeds the tree
/// memo, and every other published output the output memo, so consumers in
/// this process never inspect them again ([`read_staged`]).
///
/// A remote-only output (Build without the Bytes) without a file is valid
/// while `stay_remote` admits it and its metadata has not expired
/// (`--experimental_remote_cache_ttl`); otherwise the action reruns, which
/// downloads it (ActionCacheChecker with RemoteOutputChecker
/// .shouldTrustMetadata). Once materialized it is an ordinary output.
fn cache_valid(
    directory: &Path,
    key: &str,
    outputs: &[PathBuf],
    (trees, links): (&BTreeSet<PathBuf>, &BTreeSet<PathBuf>),
    root: &Path,
    write_stamps: bool,
    stay_remote: &dyn Fn(&Path) -> bool,
) -> Option<(Listings, bool)> {
    let manifest_path = directory.join("manifest.json");
    let mut validated = Vec::new();
    let mut values = Vec::new();
    let mut remote_values = Vec::new();
    let mut check = || -> Result<Option<(Listings, bool)>, String> {
        let bytes = read_manifest(&manifest_path, root)?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if (manifest.format != MANIFEST_FORMAT && manifest.format != transient_manifest_format())
            || manifest.key != key
            || manifest.outputs.len() != outputs.len()
        {
            return Ok(None);
        }
        let mut listings = BTreeMap::new();
        let mut stamps = tree_stamps::EntryStamps::new(directory, &bytes);
        for (index, (entry, name)) in manifest.outputs.iter().zip(outputs).enumerate() {
            if entry.name != hex(name.as_os_str().as_bytes()) {
                return Ok(None);
            }
            let mut path = directory.join("outputs").join(name);
            // An unresolved symlink output is still a symlink with the
            // recorded link text, whose value the digest is.
            if links.contains(name) {
                let Some(target) = &entry.symlink else {
                    return Ok(None);
                };
                let text = read_unresolved_symlink(&path)?;
                let text = text.as_os_str().as_bytes();
                if hex(text) != *target
                    || !unresolved_symlink_digest(text).spelled(&entry.digest)
                    || entry.tree.is_some()
                {
                    return Ok(None);
                }
                values.push((
                    path,
                    PublishedValue::Link(PathBuf::from(OsStr::from_bytes(text))),
                ));
                continue;
            }
            let published = path.clone();
            if let Some(target) = &entry.symlink {
                // A symlink output still names the recorded target, which
                // still has the recorded contents and mode.
                let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                if !metadata.file_type().is_symlink()
                    || hex(fs::read_link(&path)
                        .map_err(|e| e.to_string())?
                        .as_os_str()
                        .as_bytes())
                        != *target
                {
                    return Ok(None);
                }
                if let Some(tree) = &entry.runfiles
                    && !runfiles_tree_valid(&directory.join("outputs"), name, tree, root, |dir| {
                        stamps.runfiles(index, dir, tree, root, || {
                            runfiles_listing(dir, Some(root)).ok().as_ref() == Some(&tree.entries)
                        })
                    })
                {
                    return Ok(None);
                }
                path = resolve_published(&path, Some(root))?.0;
            }
            match (&entry.tree, trees.contains(name)) {
                (Some(expected), true) => {
                    // A published tree (also a symlink output's target) by
                    // its directory stamps; any other tree in full.
                    let tree = if published_output(Some(root), &path) {
                        stamps.tree(index, &path, expected, root)?
                    } else {
                        tree_valid(&path, expected, root)?
                    };
                    let Some(tree) = tree else {
                        return Ok(None);
                    };
                    listings.insert(name.clone(), tree_listing(&tree));
                    validated.push((path, tree));
                }
                (None, false)
                    if entry.remote.is_some()
                        && entry.symlink.is_none()
                        && fs::symlink_metadata(&path)
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
                {
                    let remote = entry.remote.as_ref().expect("checked");
                    if !stay_remote(name) || !crate::remote_outputs::alive(remote.expires) {
                        return Ok(None);
                    }
                    remote_values.push((
                        path,
                        name.clone(),
                        crate::remote_outputs::RemoteFile {
                            hash: entry.digest.clone(),
                            size: remote.size,
                        },
                    ));
                }
                (None, false) => {
                    // read_input (no symlink to follow), with the file's
                    // identity for the output tree.
                    let (actual, identity) = if store_file(Some(root), &path) {
                        (read_input(&path, Some(root), false)?, None)
                    } else {
                        let metadata = regular_file(&path, Some(root))?;
                        let identity = (
                            metadata.dev(),
                            metadata.ino(),
                            (metadata.mtime(), metadata.mtime_nsec()),
                        );
                        let owned = owned_by(Some(root), &path);
                        (
                            read_regular_from(&path, metadata, owned, false)?,
                            Some(identity),
                        )
                    };
                    if actual.mode != entry.mode || !actual.digest.spelled(&entry.digest) {
                        return Ok(None);
                    }
                    // What a consumer reads through the published symlinks:
                    // a published output, or a file of the immutable stores
                    // (a repository tree's file, which the file memo keeps
                    // by its path for the whole process anyway); a source
                    // keeps the checks of its own area on every use.
                    if published_output(Some(root), &actual.path)
                        || store_file(Some(root), &actual.path)
                    {
                        let identity = identity.filter(|_| actual.path == published);
                        values.push((published, PublishedValue::File(actual, identity)));
                    }
                }
                _ => return Ok(None),
            }
        }
        let pending = stamps.finish(write_stamps);
        Ok(Some((listings, pending)))
    };
    let (listings, pending) = check().unwrap_or(None)?;
    for (path, tree) in validated {
        if published_output(Some(root), &path) {
            remember_tree(path, Arc::new(tree));
        }
    }
    remember_outputs(root, values);
    for (path, exec, file) in remote_values {
        crate::remote_outputs::register(path, exec, file);
    }
    Some((listings, pending))
}

/// The bytes of an entry's manifest: a regular file (never through a
/// symlink, also not at the leaf) with no linked ancestor, opened once and
/// inspected through its descriptor.
fn read_manifest(path: &Path, root: &Path) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|e| io_error("cannot read manifest", path, e))?;
    let metadata = file
        .metadata()
        .map_err(|e| io_error("cannot inspect", path, e))?;
    let metadata = checked_path(path, Some(root), Some(metadata))?;
    if !metadata.is_file() {
        return Err(format!("expected regular file: '{}'", path.display()));
    }
    // The entry's last use, for the cache's garbage collection (at most
    // once per day per entry; docs/CACHE_GC.md).
    crate::cache_gc::note_used(path, &metadata);
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0) + 1);
    file.read_to_end(&mut bytes)
        .map_err(|e| io_error("cannot read manifest", path, e))?;
    Ok(bytes)
}

/// The TMPDIR every local spawn runs with, standalone and sandboxed alike:
/// the client's `TMPDIR`, or `/tmp` when it is unset or empty
/// (PosixLocalEnvProvider.rewriteLocalEnv,
/// exec/local/PosixLocalEnvProvider.java:41-59, which every local runner —
/// StandaloneSpawnStrategy, LinuxSandboxedSpawnRunner:269-270,
/// ProcessWrapperSandboxedSpawnRunner:76-77 — applies). The short `/tmp`
/// fallback is deliberate (bazel#4376): tools bind Unix sockets below TMPDIR
/// and `sun_path` holds ~108 bytes, which a per-action directory below the
/// cache would exceed. The value is used as given (a relative one resolves
/// from the action's working directory, as under Bazel); the client
/// environment is this process's environment.
pub(crate) fn local_tmpdir() -> PathBuf {
    std::env::var_os("TMPDIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

fn fresh_work(parent: &Path, key: &str) -> Result<WorkDir, String> {
    loop {
        let n = NEXT_WORK.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("{key}-{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(WorkDir(path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_error("cannot create work directory", &path, e)),
        }
    }
}

fn remove_stale(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
                remove_directory(path)
            } else {
                fs::remove_file(path)
            };
            match result {
                // Another thread removed it first (two actions validating
                // one shared blob): the entry is gone either way.
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => {
                    result.map_err(|e| io_error("cannot remove invalid cache entry", path, e))
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error("cannot inspect cache entry", path, e)),
    }
}

// Read through the original file handle, not an action-controlled path. Limit
// reads even if a background child continues appending after the shell exits.
fn log_tail(file: &mut File) -> io::Result<String> {
    let length = file.metadata()?.len();
    let start = length.saturating_sub(LOG_TAIL_BYTES as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES as u64).read_to_end(&mut bytes)?;
    let mut result = String::new();
    if start != 0 {
        result.push_str("[truncated: showing last 65536 bytes]\n");
    }
    result.push_str(&String::from_utf8_lossy(&bytes));
    Ok(result)
}

/// A spawn's whole log, or in its place the oversize notice
/// (crate::output_filter::oversized) without reading it.
fn read_log(file: &mut File, path: &Path, name: &str, id: &str) -> io::Result<Vec<u8>> {
    let length = file.metadata()?.len();
    if let Some(notice) = crate::output_filter::oversized(name, id, path, length) {
        return Ok(notice);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Creates an action log (`create_new`: a retry after descriptor exhaustion
/// finds nothing, as the failed open created nothing).
fn create_log(path: &Path) -> Result<File, String> {
    crate::fd_budget::retry(|| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    })
    .map_err(|e| io_error("cannot create action log", path, e))
}

/// An action log the spawn wrote, opened again for reading: the executor
/// hands its own descriptors to the spawn and keeps none while it runs.
fn reopen_log(path: &Path) -> io::Result<crate::fd_budget::Reader> {
    crate::fd_budget::open_reader(path)
}

// On Linux an executable can transiently remain open for writing in another
// concurrently spawned child, even after our own write has closed its fd.
// crate::spawn_lock removes that race for every executable this process writes
// through it and every start through crate::spawn_lock::spawn (Bazel instead
// serializes starts, JavaSubprocessFactory.java:124-157, and has no retry).
// This bounded retry stays as a last resort for writers outside that
// discipline (another process, or a file made executable after an unguarded
// write). Retry only an ETXTBSY spawn error: exec has not succeeded, so the
// action has not run. Never retry wait errors or exit statuses. The injected
// backoff keeps retry-count/error-classification tests deterministic and free
// of sleeps.
fn retry_spawn<T>(
    mut spawn: impl FnMut() -> io::Result<T>,
    mut backoff: impl FnMut(Duration),
) -> io::Result<T> {
    let mut delays = SPAWN_RETRY_DELAYS_MS.into_iter();
    loop {
        match spawn() {
            Err(error) if cfg!(target_os = "linux") && error.raw_os_error() == Some(26) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                backoff(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
}

/// How the interrupt of a failed build stops a spawn of `strategy`
/// (crate::interrupt): the namespace sandbox like linux-sandbox (SIGTERM,
/// SIGKILL after the grace period), every other local spawn like the
/// process-wrapper (SIGKILL at once; the darwin sandbox runs under it).
fn interrupt_stop(strategy: crate::sandbox::Strategy) -> crate::interrupt::Stop {
    if strategy == crate::sandbox::Strategy::Sandboxed
        && crate::sandbox::backend() == crate::sandbox::Backend::Namespaces
    {
        crate::interrupt::Stop::Graceful
    } else {
        crate::interrupt::Stop::Abrupt
    }
}

/// The interrupt of a failed build happened (crate::interrupt): a spawn of
/// `action` does not start.
fn check_interrupt(action: &Action) -> Result<(), String> {
    match &action.execution_cancel {
        Some(interrupt) if interrupt.is_set() => Err(crate::interrupt::interrupted(&action.id)),
        _ => Ok(()),
    }
}

/// Waits for `action`'s spawn, which the interrupt of a failed build stops
/// meanwhile (crate::interrupt): then whatever it ended with is no result,
/// and the error is [`crate::interrupt::interrupted`].
fn wait_spawn(
    action: &Action,
    child: &mut crate::process_wrapper::Spawned,
    strategy: crate::sandbox::Strategy,
) -> Result<std::process::ExitStatus, String> {
    let registration = action.execution_cancel.as_ref().and_then(|interrupt| {
        child
            .stopper()
            .map(|stopper| interrupt.register(stopper, interrupt_stop(strategy)))
    });
    let status = child
        .wait()
        .map_err(|e| format!("cannot wait for action '{}': {e}", action.id))?;
    if registration.is_some_and(|registration| registration.interrupted()) {
        return Err(crate::interrupt::interrupted(&action.id));
    }
    Ok(status)
}

/// StringUtilities.replaceAllLiteral (util/StringUtilities.java:70-88) on
/// internal bytes: non-overlapping, left to right; an empty key is a no-op.
fn replace_all_literal(input: &[u8], literal: &[u8], replacement: &[u8]) -> Vec<u8> {
    if literal.is_empty() {
        return input.to_vec();
    }
    let mut result = Vec::with_capacity(input.len());
    let mut start = 0;
    while let Some(offset) = input[start..]
        .windows(literal.len())
        .position(|window| window == literal)
    {
        result.extend_from_slice(&input[start..start + offset]);
        result.extend_from_slice(replacement);
        start += offset + literal.len();
    }
    result.extend_from_slice(&input[start..]);
    result
}

/// Run a native transform; the output is left in the execution root.
fn run_transform(
    action: &Action,
    transform: &Transform,
    prepared: &PreparedAction,
    execroot: &Path,
    store: (&Path, &Path),
) -> Result<(), String> {
    let output = execroot.join(&action.outputs[0]);
    let inputs = &prepared.inputs;
    let origin = |destination: &Path| -> Result<&Path, String> {
        prepared
            .origins
            .get(destination)
            .map(PathBuf::as_path)
            .ok_or_else(|| format!("missing runfiles input '{}'", destination.display()))
    };
    match transform {
        Transform::BuildInfo { .. } => {
            Err("build info transform must be resolved during planning".to_owned())
        }
        Transform::WorkspaceStatus { .. } => Err(
            "internal error: a workspace status placeholder must be expanded before execution"
                .to_owned(),
        ),
        Transform::Unsupported { message } => Err(message.clone()),
        // UnresolvedSymlinkAction.execute: outputPath.createSymbolicLink(
        // PathFragment.create(target), targetType).
        Transform::UnresolvedSymlink {
            target, progress, ..
        } => std::os::unix::fs::symlink(unresolved_link_text(target), &output).map_err(|e| {
            format!(
                "{progress} failed: failed to create symbolic link '{}' with target '{target}' due to I/O error: {}",
                action.outputs[0].display(),
                io_error("cannot create symbolic link", &output, e)
            )
        }),
        Transform::RunfilesManifest { entries } => {
            let mut sorted: Vec<&(std::sync::Arc<str>, Option<SharedPath>)> = entries.iter().collect();
            sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let mut text = Vec::new();
            for (path, destination) in sorted {
                let target = match destination {
                    // An unresolved symlink's line names its link text
                    // (SourceManifestAction.writeFile :301-312).
                    Some(destination) => Some(match inputs.get(destination.as_path()) {
                        Some(Staged::Symlink(link)) => link.as_path(),
                        _ => origin(destination)?,
                    })
                    .map(|target| {
                        target.to_str().ok_or_else(|| {
                            format!(
                                "runfiles target '{}' is not valid UTF-8",
                                destination.display()
                            )
                        })
                    })
                    .transpose()?,
                    None => None,
                };
                crate::runfiles::manifest_line(path, target, &mut text);
            }
            write_file(&output, &text, 0)
        }
        Transform::RunfilesTree {
            entries,
            manifest,
            executable,
            create,
        } => {
            // The output is `<dir>/MANIFEST`; validate_structure checked it.
            let directory = output.parent().expect("validated MANIFEST parent");
            ensure_directory(directory)?;
            if *create {
                for (path, destination) in entries.iter() {
                    if &**path == "MANIFEST" {
                        // linkManifest replaces it (SymlinkTreeHelper.java:167-176).
                        continue;
                    }
                    if path.starts_with("MANIFEST/") {
                        return Err(format!(
                            "runfiles entry '{path}' is below the runfiles MANIFEST"
                        ));
                    }
                    let link = directory.join(&**path);
                    if let Some(parent) = link.parent() {
                        ensure_directory(parent)?;
                    }
                    match destination {
                        // Unresolved symlinks are created textually
                        // (SymlinkTreeHelper.createRunfilesSymlinks).
                        Some(destination) => {
                            let target = match inputs.get(destination.as_path()) {
                                Some(Staged::Symlink(text)) => text.as_path(),
                                _ => origin(destination)?,
                            };
                            std::os::unix::fs::symlink(target, &link)
                                .map_err(|e| io_error("cannot create symbolic link", &link, e))?
                        }
                        None => {
                            // FileSystemUtils.createEmptyFile: 0666 & ~umask.
                            write_file(&link, b"", 0)?;
                            set_mode(&link, 0o644)?;
                        }
                    }
                }
            }
            // createWorkspaceSubdirectory (SymlinkTreeHelper.java:178-188).
            ensure_directory(&directory.join(crate::runfiles::WORKSPACE_NAME))?;
            std::os::unix::fs::symlink(origin(manifest)?, &output)
                .map_err(|e| io_error("cannot create symbolic link", &output, e))?;
            if let Some(executable) = executable {
                let Some(Staged::File(input)) = inputs.get(executable) else {
                    return Err(format!(
                        "runfiles tree executable '{}' is not a regular file",
                        executable.display()
                    ));
                };
                let sibling = execroot.join(executable);
                if let Some(parent) = sibling.parent() {
                    ensure_directory(parent)?;
                }
                let (cas, root) = store;
                link_ensured_blob(cas, root, input, &sibling, blob_mode(input))?;
            }
            Ok(())
        }
        Transform::TemplateKeyed {
            template,
            substitutions,
            executable,
            ..
        }
        | Transform::Template {
            template,
            substitutions,
            executable,
        } => {
            let Some(Staged::File(input)) = inputs.get(template) else {
                return Err(format!(
                    "failed to load template file '{}': not a regular file",
                    template.display()
                ));
            };
            let mut text =
                fs::read(&input.path).map_err(|e| io_error("cannot read", &input.path, e))?;
            if digest(&text) != input.digest {
                return Err(format!(
                    "input '{}' changed while it was being read",
                    input.path.display()
                ));
            }
            for (key, value) in substitutions {
                text = replace_all_literal(&text, key, value);
            }
            write_executable_file(&output, &text, if *executable { 0o111 } else { 0 })
        }
        Transform::Symlink {
            target,
            require_executable,
            progress,
        } => {
            let tree_output = action.extra.tree_outputs.contains(&action.outputs[0]);
            match inputs.get(target) {
                Some(Staged::File(input)) if !tree_output => {
                    // SymlinkAction.maybeVerifyTargetIsExecutable
                    // (analysis/actions/SymlinkAction.java:296-330): S_IXUSR.
                    if *require_executable && input.mode & 0o100 == 0 {
                        return Err(format!(
                            "{progress} failed: failed to create symbolic link '{}': file '{}' is not executable",
                            action.outputs[0].display(),
                            target.display()
                        ));
                    }
                }
                Some(Staged::Tree(_)) if tree_output => {
                    // SymlinkAction.execute deletes the tree directory
                    // created before execution (:232-236).
                    remove_directory(&output)
                        .map_err(|e| io_error("cannot replace", &output, e))?;
                }
                _ => {
                    return Err(format!(
                        "symlink target '{}' and output '{}' must both be files or both be directories",
                        target.display(),
                        action.outputs[0].display()
                    ));
                }
            }
            // outputPath.createSymbolicLink(targetPath) with the target's
            // absolute input path (SymlinkAction.java:221-238).
            std::os::unix::fs::symlink(&prepared.origins[target], &output)
                .map_err(|e| io_error("cannot create symbolic link", &output, e))
        }
    }
}

/// The entries below a runfiles tree root other than its `MANIFEST`, in byte
/// order, without following symlinks. `cache`: the canonical cache root for
/// a published tree ([`no_linked_ancestor`]).
fn runfiles_listing(root: &Path, cache: Option<&Path>) -> Result<Vec<(String, String)>, String> {
    real_directory(root, cache)?;
    let mut listing = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let directory = root.join(&relative);
        let mut names = fs::read_dir(&directory)
            .map_err(|e| io_error("cannot list directory", &directory, e))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| io_error("cannot list directory", &directory, e))?;
        names.sort();
        for name in names {
            let child = relative.join(&name);
            if child == Path::new("MANIFEST") {
                continue;
            }
            let path = root.join(&child);
            let metadata =
                fs::symlink_metadata(&path).map_err(|e| io_error("cannot inspect", &path, e))?;
            let kind = if metadata.file_type().is_symlink() {
                let target =
                    fs::read_link(&path).map_err(|e| io_error("cannot read link", &path, e))?;
                format!("link:{}", hex(target.as_os_str().as_bytes()))
            } else if metadata.is_dir() {
                pending.push(child.clone());
                "dir".to_owned()
            } else if metadata.is_file() && metadata.len() == 0 {
                "empty".to_owned()
            } else {
                return Err(format!(
                    "runfiles tree entry '{}' is not a symlink, directory or empty file",
                    path.display()
                ));
            };
            listing.push((hex(child.as_os_str().as_bytes()), kind));
        }
    }
    listing.sort();
    Ok(listing)
}

/// Move a created runfiles tree (all of `<dir>` but its already published
/// MANIFEST) and the executable sibling (its blob's inode) into the
/// completed outputs.
fn publish_runfiles_tree(
    execroot: &Path,
    outputs: &Path,
    manifest: &Path,
    sibling: Option<(&PathBuf, &Input)>,
) -> Result<RunfilesTreeManifest, String> {
    let relative = manifest.parent().expect("validated MANIFEST parent");
    let source = execroot.join(relative);
    let target = outputs.join(relative);
    let entries = runfiles_listing(&source, None)?;
    for entry in fs::read_dir(&source).map_err(|e| io_error("cannot list directory", &source, e))? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        fs::rename(source.join(&name), target.join(&name))
            .map_err(|e| io_error("cannot publish", &target.join(&name), e))?;
    }
    let sibling_file = match sibling {
        Some((sibling, input)) => {
            let from = execroot.join(sibling);
            let to = outputs.join(sibling);
            if let Some(parent) = to.parent() {
                ensure_directory(parent)?;
            }
            fs::rename(&from, &to).map_err(|e| io_error("cannot publish", &to, e))?;
            Some((
                hex(sibling.as_os_str().as_bytes()),
                input.digest.hex(),
                blob_mode(input),
            ))
        }
        None => None,
    };
    Ok(RunfilesTreeManifest {
        entries,
        sibling_file,
    })
}

/// A published runfiles tree still has exactly the recorded entries, and the
/// executable sibling is still a regular file with the recorded digest and
/// mode.
fn runfiles_tree_valid(
    outputs: &Path,
    manifest: &Path,
    expected: &RunfilesTreeManifest,
    root: &Path,
    entries_valid: impl FnOnce(&Path) -> bool,
) -> bool {
    let relative = manifest.parent().unwrap_or(Path::new(""));
    // The listing (runfiles_listing), or its directory stamps.
    if !entries_valid(&outputs.join(relative)) {
        return false;
    }
    match &expected.sibling_file {
        None => true,
        Some((name, digest, mode)) => {
            let Some(name) = unhex(name) else {
                return false;
            };
            let path = outputs.join(std::ffi::OsStr::from_bytes(&name));
            read_input(&path, Some(root), false)
                .is_ok_and(|actual| actual.digest.spelled(digest) && actual.mode == *mode)
        }
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Execute an action or return its verified cached outputs in declaration order.
///
/// Executable bits are preserved and keyed. Other permission bits, timestamps,
/// and source path spellings are not inputs. Only declared regular output files
/// and tree outputs are published; undeclared files are discarded. The cache uses per-key
/// cross-process locks, so unrelated actions may execute concurrently.
/// Shell commands are trusted and unsandboxed, run with Bash; `shell_strict` adds
/// -e -o pipefail for genrules, while custom run_shell actions use only -c.
/// All shell actions get an empty `$0`, then literal `$1`, `$2`, ... . Processes get
/// exactly their fixed environment, the resolved inherited values over it, and
/// the fresh TMPDIR (which replaces any TMPDIR entry); no other caller variables leak in.
/// Direct programs receive arguments verbatim, without a shell or strictness flags.
/// Relative programs containing a slash resolve in the action working directory;
/// bare names search PATH, and absolute paths are accepted. Host executables are
/// trusted, unsandboxed, and not content-keyed unless declared as action inputs.
/// Native writes spawn no subprocess and set output permissions to 0644 or 0755.
/// Logs are spooled to temporary files; at most the last 64 KiB per stream is
/// decoded (lossily) for diagnostics. Successful log tails are replayed to stderr,
/// keeping stdout artifact-only. Cache hits do not replay logs. Disk usage is not
/// capped; logs are removed with the working directory.
/// Linux ETXTBSY spawn failures get at most seven retries (127 ms total requested
/// backoff). Once a child starts, its wait result and exit status are never retried.
/// Input files are staged as read-only hardlinks to store blobs (0444 plus
/// their executable bits); a process that changes one in place fails.
/// A regular file (or a source directory) read by content for a process
/// outside the action graph (a test action, crate::test_runner, N23g): its
/// digest and executable bits, staged like any action input.
#[derive(Clone)]
pub struct ContentInput(Staged);

impl ContentInput {
    /// The SHA-256 in lowercase hex: a file's content digest, a source
    /// directory's framed listing (the action key's framing of it).
    pub fn digest(&self) -> String {
        match &self.0 {
            Staged::File(input) => input.digest.hex(),
            staged => {
                let mut hash = Sha256::new();
                frame_staged(&mut hash, staged);
                hex(&hash.finalize())
            }
        }
    }

    /// [`Self::digest`]'s 32 bytes, without the hex spelling.
    fn identity(&self) -> [u8; 32] {
        match &self.0 {
            Staged::File(input) => input.digest.0,
            staged => {
                let mut hash = Sha256::new();
                frame_staged(&mut hash, staged);
                hash.finalize().into()
            }
        }
    }

    pub fn executable(&self) -> bool {
        match &self.0 {
            Staged::File(input) => input.executable != 0,
            _ => false,
        }
    }

    /// Adds this input at `destination` to a remote spawn's input root
    /// (crate::remote_cache::SpawnSpec, MerkleTreeComputer as for
    /// [`remote_action`]'s inputs) and where its blobs' bytes are.
    pub fn add_remote<'a>(
        &'a self,
        destination: &str,
        spec: &mut crate::remote_cache::SpawnSpec,
        blobs: &mut BTreeMap<crate::reapi::Digest, crate::remote_cache::BlobSource<'a>>,
    ) -> Result<(), String> {
        let mut add = |path: String, input: &'a Input| {
            let digest = crate::reapi::Digest {
                hash: input.digest.hex(),
                size: input.size,
            };
            blobs
                .entry(digest.clone())
                .or_insert(crate::remote_cache::BlobSource::File(input.path.as_path()));
            spec.inputs.insert(path, digest);
        };
        let join = |name: &Path| -> Result<String, String> {
            crate::remote_cache::path_string(&Path::new(destination).join(name))
        };
        match &self.0 {
            Staged::File(input) => add(destination.to_owned(), input),
            Staged::Tree(tree) => {
                if tree.files.is_empty() {
                    spec.directories.insert(destination.to_owned());
                }
                for (name, input) in &tree.files {
                    add(join(name)?, input);
                }
            }
            Staged::SourceDirectory(directory) => {
                if let Some(link) = directory.dangling.keys().next() {
                    return Err(format!(
                        "The file type of '{}' is not supported.",
                        Path::new(destination).join(link).display()
                    ));
                }
                if directory.files.is_empty() {
                    spec.directories.insert(destination.to_owned());
                }
                for (name, input) in &directory.files {
                    add(join(name)?, input);
                }
            }
            Staged::Symlink(text) => {
                let text = text
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 symlink target of '{destination}'"))?;
                spec.symlinks
                    .insert(destination.to_owned(), text.to_owned());
            }
        }
        Ok(())
    }
}

/// The canonical cache root, created if needed, and its store directory.
fn cache_store(cache_root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let directories = ensure_cache(cache_root)?;
    Ok((directories.root.clone(), directories.cas.clone()))
}

/// The canonical cache root and the directories every action uses below it
/// ([`ensure_cache`]).
struct CacheDirectories {
    root: PathBuf,
    actions: PathBuf,
    locks: PathBuf,
    work: PathBuf,
    cas: PathBuf,
    /// `locks` opened: a hit opens its entry's lock relative to it (one
    /// component to look up; absolute lookups serialize on overlay file
    /// systems).
    locks_fd: Option<std::os::fd::OwnedFd>,
}

/// Cache roots (as the caller spells them) whose directories this process
/// created or found to be real directories, with their canonical paths.
fn ensured_caches() -> &'static Mutex<HashMap<PathBuf, Arc<CacheDirectories>>> {
    static MEMO: OnceLock<Mutex<HashMap<PathBuf, Arc<CacheDirectories>>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The directories of `cache_root` when this process already ensured them.
fn ensured_cache(cache_root: &Path) -> Option<Arc<CacheDirectories>> {
    ensured_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cache_root)
        .cloned()
}

/// Forget that `cache_root`'s directories exist (one of them was found
/// missing): the next [`ensure_cache`] creates them again.
/// The owner file of process `pid`'s work directories in `work`
/// ([`claim_work`]).
fn work_owner_file(work: &Path, pid: u32) -> PathBuf {
    work.join(format!(".owner-{pid}"))
}

/// The process whose work directory `name` is (`{key}-{pid}-{n}`,
/// [`fresh_work`], the key a SHA-256 in hex; or a tree it moved to the
/// trash, `trash-{pid}-{n}`, crate::action::trash), or `None` for any other
/// name.
fn work_owner(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    let mut parts = name.split('-');
    let (key, pid, n) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || !(key == "trash" || key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || n.is_empty()
        || !n.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    pid.parse().ok()
}

/// Claim this process's work directories in `work`: its owner file
/// `.owner-<pid>`, exclusively locked (flock) for the rest of the process,
/// so that another process can tell them from a dead one's even after the
/// pid is reused ([`sweep_work`]). Taken (and held) once per directory; a
/// removed owner file (a test removing a cache) is claimed again.
/// This process's claimed owner files, by work directory ([`claim_work`]),
/// unlocked explicitly when released (crate::file_lock).
static CLAIMED: Mutex<Option<HashMap<PathBuf, HeldLock>>> = Mutex::new(None);

fn claim_work(work: &Path) -> Result<(), String> {
    let owner = work_owner_file(work, std::process::id());
    let mut claimed = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    let claimed = claimed.get_or_insert_with(HashMap::new);
    if claimed.contains_key(work) {
        return Ok(());
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&owner)
        .map_err(|e| io_error("cannot create", &owner, e))?;
    // Blocking: a sweeper holding a dead predecessor's lock of this pid's
    // file finishes (removing that process's directories and the file)
    // before this process creates any.
    FileExt::lock_exclusive(&file).map_err(|e| io_error("cannot lock", &owner, e))?;
    claimed.insert(work.to_path_buf(), HeldLock::new(file));
    Ok(())
}

/// The end of a scheduler's execution on `cache_root` (its last
/// reuse::StashScope): its owner file goes (unlinked while still locked,
/// then unlocked), so that a command leaves nothing in `work/`. Work
/// directories of this process created later or left behind (a
/// `--sandbox_debug` root) are then kept while the pid runs (sweep_work's
/// fallback).
pub(crate) fn release_cache_work(cache_root: &Path) {
    let Some(directories) = ensured_cache(cache_root) else {
        return;
    };
    let mut claimed = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(file) = claimed
        .as_mut()
        .and_then(|claimed| claimed.remove(&directories.work))
    {
        let _ = fs::remove_file(work_owner_file(&directories.work, std::process::id()));
        drop(file);
    }
}

/// Remove the work directories in `work` of processes that are gone, and
/// their owner files (best effort; an error leaves the entry). A process is
/// gone when its owner file can be locked ([`claim_work`]: a live owner
/// holds the lock until it exits, also a process that reused the pid); a
/// work directory without an owner file (an older binary's) only when no
/// process has its pid. This process's own are never touched.
fn sweep_work(work: &Path) {
    let own = std::process::id();
    let Ok(entries) = fs::read_dir(work) else {
        return;
    };
    let mut directories: BTreeMap<u32, Vec<PathBuf>> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = match work_owner(&name) {
            Some(pid) => Some(pid),
            None => name
                .to_str()
                .and_then(|name| name.strip_prefix(".owner-"))
                .and_then(|pid| pid.parse().ok()),
        };
        if let Some(pid) = pid.filter(|pid| *pid != own) {
            let paths = directories.entry(pid).or_default();
            if work_owner(&name).is_some() {
                paths.push(entry.path());
            }
        }
    }
    for (pid, paths) in directories {
        let owner = work_owner_file(work, pid);
        match File::open(&owner) {
            Ok(file) => {
                if FileExt::try_lock_exclusive(&file).is_err() {
                    continue;
                }
                // Unlocked explicitly when done (crate::file_lock).
                let _file = HeldLock::new(file);
                let mut removed = true;
                for path in &paths {
                    removed &= remove_directory(path).is_ok();
                }
                // Unlinked while locked: a process reusing the pid that
                // opened the old file waits for this lock, then holds a
                // lock on an unlinked file (its directories are then kept
                // as long as the pid runs, below).
                if removed {
                    let _ = fs::remove_file(&owner);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !crate::platform::process_exists(pid) {
                    for path in &paths {
                        let _ = remove_directory(path);
                    }
                }
            }
            Err(_) => {}
        }
    }
}

fn forget_ensured_cache(cache_root: &Path) {
    // The cache was removed: its owner file with it (claimed again).
    if let Some(directories) = ensured_cache(cache_root) {
        let mut claimed = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(claimed) = claimed.as_mut() {
            claimed.remove(&directories.work);
        }
    }
    ensured_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(cache_root);
}

/// Create the cache root and its `actions/`, `locks/`, `work/` and `cas/`
/// directories (each must be a real directory) once per process and cache
/// root, instead of once per action: a warm build checks tens of thousands
/// of actions, and `create_dir_all` plus `canonicalize` (a `readlink` per
/// path component) for each cost more than most cache checks. Nothing
/// bazel-rs runs removes them while a command runs; a test that removes a
/// cache sees [`forget_ensured_cache`] (the lock of the next action is
/// missing) and the directories created again.
fn ensure_cache(cache_root: &Path) -> Result<Arc<CacheDirectories>, String> {
    if let Some(directories) = ensured_cache(cache_root) {
        // Claimed again after an execution's end released it.
        claim_work(&directories.work)?;
        return Ok(directories);
    }
    fs::create_dir_all(cache_root).map_err(|e| io_error("cannot create cache", cache_root, e))?;
    // A cache made just now is this command's: registered and locked
    // (crate::cache_gc::adopt).
    crate::cache_gc::adopt();
    let root = fs::canonicalize(cache_root)
        .map_err(|e| io_error("cannot resolve cache", cache_root, e))?;
    let mut directories = CacheDirectories {
        actions: root.join("actions"),
        locks: root.join("locks"),
        work: root.join("work"),
        cas: root.join(CAS),
        root,
        locks_fd: None,
    };
    for path in [
        &directories.actions,
        &directories.locks,
        &directories.work,
        &directories.cas,
    ] {
        ensure_directory(path)?;
    }
    directories.locks_fd = rustix::fs::open(
        &directories.locks,
        rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .ok();
    // This process's work directories are claimed before it creates any;
    // those of processes that are gone go (a killed command's execution
    // roots, stashed ones among them: docs/HARDLINK_STAGING.md).
    claim_work(&directories.work)?;
    sweep_work(&directories.work);
    let directories = Arc::new(directories);
    ensured_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cache_root.to_path_buf(), Arc::clone(&directories));
    Ok(directories)
}

/// A held advisory lock (flock), released explicitly when dropped
/// (crate::file_lock): closing the descriptor alone does not release it
/// while a child process that another thread forks meanwhile holds a copy
/// (until its exec), so a concurrent check of the same key would find it
/// busy (the shared check skipped, an exclusive lock waiting).
use crate::file_lock::Held as HeldLock;

/// Open (creating it) an action's lock file, never through a symlink.
fn open_lock(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    crate::fd_budget::retry(|| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
    })
}

/// Whether opening a lock failed because something other than a regular
/// file is at its path: a symlink (ELOOP under `O_NOFOLLOW`) or a directory.
fn not_a_lock_file(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
        || error.kind() == io::ErrorKind::IsADirectory
}

/// Read `path` (a source file or a published output; published symlink
/// outputs are followed) by content, like an action input (prepare). A
/// source directory (a real directory outside the cache's published outputs,
/// a runfile like Bazel's runfiles link to it) is read like a source
/// directory input.
pub fn read_content_input(cache_root: &Path, path: &Path) -> Result<ContentInput, String> {
    let (root, _) = cache_store(cache_root)?;
    let directory = !published_output(Some(&root), path)
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    if directory {
        return Ok(ContentInput(Staged::SourceDirectory(source_directory(
            path,
            Some(&root),
        )?)));
    }
    read_input(path, Some(&root), true).map(|input| ContentInput(Staged::File(input)))
}

/// An unresolved symlink artifact's published symlink as a content input:
/// its link text, staged as a symlink with that text (a test's runfiles,
/// SymlinkTreeHelper.createRunfilesSymlinks).
pub fn read_symlink_input(path: &Path) -> Result<ContentInput, String> {
    Ok(ContentInput(Staged::Symlink(read_unresolved_symlink(
        path,
    )?)))
}

/// A runfile's source read by content ([`read_content_source`]).
pub enum ContentSource {
    File(ContentInput),
    /// A tree artifact with files: its files by their paths below the tree.
    Tree(Vec<(PathBuf, ContentInput)>),
    /// A tree artifact without files: its (empty) directories by their
    /// paths below the tree, none for an empty tree. A spawn's input map
    /// holds the tree itself (SpawnInputExpander), which genuine presents
    /// as the published read-only tree ([`stage_fileless_tree`]).
    FilelessTree(Vec<PathBuf>),
}

/// [`read_content_input`] for a runfile that may be a tree artifact (or
/// another directory): a directory is read like a tree input (a published
/// tree from the tree memo) and taken as its files, as a spawn's runfiles
/// expand a tree into its children (SpawnInputExpander
/// .addSingleRunfilesTreeToInputs, exec/SpawnInputExpander.java:87-132).
pub fn read_content_source(cache_root: &Path, path: &Path) -> Result<ContentSource, String> {
    let (root, _) = cache_store(cache_root)?;
    // A source directory is one staged directory (docs/SOURCE_DIRECTORIES.md).
    if !published_output(Some(&root), path)
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
    {
        return read_content_input(cache_root, path).map(ContentSource::File);
    }
    let (resolved, _) = resolve_published(path, Some(&root))?;
    if !fs::symlink_metadata(&resolved).is_ok_and(|metadata| metadata.is_dir()) {
        return read_input(path, Some(&root), true)
            .map(|input| ContentSource::File(ContentInput(Staged::File(input))));
    }
    match read_staged(path, InputKind::Tree, Some(&root))? {
        Staged::Tree(tree) if tree.files.is_empty() => Ok(ContentSource::FilelessTree(
            tree.directories.iter().cloned().collect(),
        )),
        Staged::Tree(tree) => Ok(ContentSource::Tree(
            tree.files
                .iter()
                .map(|(name, input)| (name.clone(), ContentInput(Staged::File(input.clone()))))
                .collect(),
        )),
        staged => Ok(ContentSource::File(ContentInput(staged))),
    }
}

/// Stage content inputs below `execroot` at their relative destinations:
/// read-only hardlinks of the cache's content-addressed store (N36), like
/// stage_inputs for an action (a source directory as a real directory).
pub fn stage_content_inputs(
    cache_root: &Path,
    inputs: &[(ContentInput, PathBuf)],
    execroot: &Path,
) -> Result<(), String> {
    let (root, cas) = cache_store(cache_root)?;
    let mut staged = BTreeMap::new();
    for (input, destination) in inputs {
        validate_relative(destination)?;
        staged.insert(destination.clone(), input.0.clone());
    }
    stage_inputs(&cas, &root, &staged, execroot, None)?;
    Ok(())
}

/// The exec path of a published output, `<cache>/actions/<key>/outputs/<exec
/// path>` (a file, a tree or an `actions.symlink` output), else `None` (a
/// source file, a repository file).
pub fn published_exec_path(cache_root: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    let (root, _) = cache_store(cache_root)?;
    let below = |root: &Path| -> Option<PathBuf> {
        let mut components = path.strip_prefix(root.join("actions")).ok()?.components();
        let (Some(Component::Normal(_)), Some(Component::Normal(outputs))) =
            (components.next(), components.next())
        else {
            return None;
        };
        let exec = components.as_path();
        (outputs == "outputs"
            && !exec.as_os_str().is_empty()
            && exec
                .components()
                .all(|component| matches!(component, Component::Normal(_))))
        .then(|| exec.to_path_buf())
    };
    Ok(below(&root).or_else(|| below(cache_root)))
}

/// A workspace (or other non-cache) source file a test's runfile links to
/// ([`stage_test_inputs`]): the test sees the live file, so its result is
/// cachable only when the file still holds the keyed content afterwards
/// ([`LiveInput::unchanged`]).
pub struct LiveInput {
    path: PathBuf,
    digest: Sha256Digest,
    executable: u32,
    /// A source directory: `digest` is its framed listing's
    /// ([`ContentInput::digest`]).
    directory: bool,
    /// Instead of a file: the sibling names bound for the test's staged
    /// repository files (`path` is the test's execution root), unchanged
    /// when no concurrent command rebound one (sibling_names).
    names: Option<sibling_names::Bindings>,
}

impl LiveInput {
    /// Whether the file still holds the content and executable bits the
    /// test's key took (read through the digest memo); a directory is read
    /// again in full (not from the per-process source directory memo).
    pub fn unchanged(&self, cache_root: &Path) -> bool {
        if let Some(names) = &self.names {
            return names.unchanged(&format!("the test in {}", self.path.display()));
        }
        let Ok((root, _)) = cache_store(cache_root) else {
            return false;
        };
        if self.directory {
            return read_source_directory(&self.path, Some(&root)).is_ok_and(|directory| {
                let mut hash = Sha256::new();
                frame_staged(&mut hash, &Staged::SourceDirectory(Arc::new(directory)));
                Sha256Digest(hash.finalize().into()) == self.digest
            });
        }
        read_input(&self.path, Some(&root), false)
            .is_ok_and(|input| input.digest == self.digest && input.executable == self.executable)
    }
}

impl ContentInput {
    /// Whether this is a source directory read by content
    /// ([`read_content_input`]).
    pub fn is_source_directory(&self) -> bool {
        matches!(self.0, Staged::SourceDirectory(_))
    }
}

/// A test's source-directory runfile at `link`: an absolute symlink to the
/// live directory `source`, as Bazel's runfiles trees and symlinked
/// sandboxes link it, which the test's key took as `input`
/// ([`read_content_input`]). Returns it as a live input, checked like a
/// live source file after the test ([`LiveInput::unchanged`]).
pub fn link_live_directory(
    cache_root: &Path,
    source: &Path,
    input: &ContentInput,
    link: &Path,
) -> Result<LiveInput, String> {
    let (root, _) = cache_store(cache_root)?;
    if !input.is_source_directory()
        || !source.is_absolute()
        || source.starts_with(&root)
        || source.starts_with(cache_root)
    {
        return Err(format!(
            "internal error: '{}' is not a source directory outside the cache",
            source.display()
        ));
    }
    if let Some(parent) = link.parent() {
        ensure_directory(parent)?;
    }
    std::os::unix::fs::symlink(source, link)
        .map_err(|e| io_error("cannot create symbolic link", link, e))?;
    let mut hash = Sha256::new();
    frame_staged(&mut hash, &input.0);
    Ok(LiveInput {
        path: source.to_path_buf(),
        digest: Sha256Digest(hash.finalize().into()),
        executable: 0,
        directory: true,
        names: None,
    })
}

/// Stage a test's inputs below `execroot` like Bazel's runfiles trees
/// (SymlinkTreeHelper) and symlinked sandboxes (SymlinkedSandboxedSpawn)
/// present them: `inputs` at their relative destinations — a source file
/// outside the cache (the workspace, a local repository) as an absolute
/// symlink to the live file, everything else as [`stage_content_inputs`]
/// stages it (store hardlinks, one inode per distinct artifact; links into
/// repository trees) — then each of `links` (destination, exec path) as an
/// absolute symlink to `<execroot>/<exec path>`, where a published output
/// is staged at its exec path. So `readlink` of a runfile names the
/// artifact's execution path (`.../bazel-out/<cfg>/bin/...`) and `realpath`
/// resolves to it, or to the workspace file for a source, as in Bazel.
/// Returns the live source files the test can see. `inputs` is consumed:
/// a test's runfiles can list hundreds of thousands of files (expanded
/// trees), each held once while staging instead of copied.
pub fn stage_test_inputs(
    cache_root: &Path,
    inputs: Vec<(ContentInput, PathBuf)>,
    links: &[(PathBuf, PathBuf)],
    execroot: &Path,
) -> Result<Vec<LiveInput>, String> {
    let (root, cas) = cache_store(cache_root)?;
    // One path, one artifact: a runfile's exec path is staged once for every
    // runfile linking to it (and for a coverage input at that path); two
    // different contents there would silently overwrite each other (in
    // Bazel an exec path names exactly one artifact). The first input at a
    // path is kept.
    let mut kept = vec![false; inputs.len()];
    {
        let mut seen: BTreeMap<&Path, ([u8; 32], bool)> = BTreeMap::new();
        for (index, (input, destination)) in inputs.iter().enumerate() {
            validate_relative(destination)?;
            let identity = (input.identity(), input.executable());
            match seen.entry(destination.as_path()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(identity);
                    kept[index] = true;
                }
                std::collections::btree_map::Entry::Occupied(entry) if *entry.get() == identity => {
                }
                std::collections::btree_map::Entry::Occupied(_) => {
                    return Err(format!(
                        "internal error: two different test inputs at '{}'",
                        destination.display()
                    ));
                }
            }
        }
    }
    let mut staged = BTreeMap::new();
    let mut live = BTreeMap::new();
    for ((input, destination), kept) in inputs.into_iter().zip(kept) {
        if !kept {
            continue;
        }
        match input.0 {
            Staged::File(file)
                if file.path.is_absolute()
                    && !file.path.starts_with(&root)
                    && !file.path.starts_with(cache_root)
                    && remote_only_input(&file.path).is_none() =>
            {
                live.insert(destination, file);
            }
            staged_input => {
                staged.insert(destination, staged_input);
            }
        }
    }
    // (Its live sources are linked below and checked by the test runner.)
    let names = stage_inputs(&cas, &root, &staged, execroot, None)?.names;
    drop(staged);
    let mut sources = Vec::with_capacity(live.len() + 1);
    sources.push(LiveInput {
        path: execroot.to_path_buf(),
        digest: Sha256Digest([0; 32]),
        executable: 0,
        directory: false,
        names: Some(names),
    });
    let symlink = |target: &Path, destination: &Path| -> Result<(), String> {
        let path = execroot.join(destination);
        if let Some(parent) = path.parent() {
            ensure_directory(parent)?;
        }
        std::os::unix::fs::symlink(target, &path)
            .map_err(|e| io_error("cannot create symbolic link", &path, e))
    };
    for (destination, file) in live {
        symlink(&file.path, &destination)?;
        sources.push(LiveInput {
            path: file.path,
            digest: file.digest,
            executable: file.executable,
            directory: false,
            names: None,
        });
    }
    for (destination, exec) in links {
        validate_relative(destination)?;
        validate_relative(exec)?;
        symlink(&execroot.join(exec), destination)?;
    }
    Ok(sources)
}

/// Before `run` executes a target from its published runfiles tree
/// `directory`: its repositories bound by canonical name beside their trees
/// (docs/REPOSITORY_SIBLING_NAMES.md), as for an action's staged inputs.
/// Best effort; nothing is persisted from a run.
pub fn bind_runfiles_names(cache_root: &Path, directory: &Path) {
    if let Ok((root, _)) = cache_store(cache_root) {
        sibling_names::bind_runfiles_tree(&root, directory);
    }
}

pub fn execute(cache_root: &Path, action: &Action) -> Result<ActionResult, String> {
    execute_with_remote_inner(cache_root, action, crate::remote_cache::active(), false)
}

/// [`execute`] for an action already verified by `scheduler::validate` with no
/// subsequent deferred or platform-string mutations.
pub(crate) fn execute_prevalidated(
    cache_root: &Path,
    action: &Action,
) -> Result<ActionResult, String> {
    execute_with_remote_inner(cache_root, action, crate::remote_cache::active(), true)
}

/// Log one executed spawn (crate::exec_log): its argv, environment, staged
/// inputs (sorted by exec path, directories expanded), declared and actual
/// outputs (read from the execution root before publication), runner and
/// exit code.
/// `action` is the executed spawn (a mapped action's mapped spawn, whose
/// argv and inputs the log shows), `real` the action: the log lists its
/// outputs at their own paths (crate::path_mapping).
#[allow(clippy::too_many_arguments)]
fn log_spawn(
    action: &Action,
    prepared: &PreparedAction,
    real: &Action,
    execroot: &Path,
    runner: &str,
    exit_code: i32,
    cache_hit: bool,
    (start, wall): (SystemTime, std::time::Duration),
    key: Option<&crate::reapi::Digest>,
) {
    use crate::exec_log::LogFile;
    let text = |path: &Path| path.display().to_string();
    // The inputs in the action's declaration order (the compact log's input
    // set order; the expanded log sorts them).
    let mut inputs: Vec<LogFile> = Vec::new();
    let file = |path: String, input: &Input, directory: Option<String>| LogFile {
        path,
        digest: Some((input.digest.hex(), input.size)),
        symlink_target: None,
        directory,
    };
    let mut seen: BTreeSet<&Path> = BTreeSet::new();
    let declared = action
        .inputs
        .iter()
        .map(|(_, destination)| destination.as_path())
        .chain(prepared.inputs.keys().map(PathBuf::as_path));
    for path in declared {
        let Some(staged) = prepared.inputs.get(path) else {
            continue;
        };
        if !seen.insert(path) {
            continue;
        }
        let exec = text(path);
        match staged {
            Staged::File(input) => inputs.push(file(exec, input, None)),
            Staged::Tree(tree) => {
                for (name, input) in &tree.files {
                    inputs.push(file(text(&path.join(name)), input, Some(exec.clone())));
                }
            }
            Staged::SourceDirectory(directory) => {
                for (name, input) in &directory.files {
                    inputs.push(file(text(&path.join(name)), input, Some(exec.clone())));
                }
            }
            Staged::Symlink(target) => inputs.push(LogFile {
                path: exec,
                digest: None,
                symlink_target: Some(text(target)),
                directory: None,
            }),
        }
    }
    for (path, content) in &action.extra.param_files {
        let digest = digest(content);
        inputs.push(LogFile {
            path: text(path),
            digest: Some((digest.hex(), content.len() as u64)),
            symlink_target: None,
            directory: None,
        });
    }
    let has = |key: &str| {
        action.execution_info.contains(key) || action.extra.execution_info.contains_key(key)
    };
    let (remote_cacheable, remotable) = remote_policy(action);
    crate::exec_log::log(crate::exec_log::Spawn {
        args: arguments(action),
        environment: resolved_environment(action)
            .into_iter()
            .map(|(name, value)| (name, value.to_string_lossy().into_owned()))
            .collect(),
        inputs,
        listed_outputs: real.outputs.iter().map(|path| text(path)).collect(),
        actual_outputs: real
            .outputs
            .iter()
            .zip(&action.outputs)
            .map(|(name, produced)| {
                let exec = text(name);
                let files = crate::exec_log::output_files(&exec, &execroot.join(produced));
                (exec, files)
            })
            .collect(),
        remotable,
        cacheable: !has("no-cache") && !has("local"),
        remote_cacheable,
        mnemonic: action.extra.mnemonic.clone(),
        runner: runner.to_owned(),
        cache_hit,
        status: if exit_code == 0 {
            String::new()
        } else {
            "NON_ZERO_EXIT".to_owned()
        },
        exit_code,
        target_label: action.id.split('#').next().unwrap_or(&action.id).to_owned(),
        digest: key.map(|key| (key.hash.clone(), key.size)),
        start,
        wall,
    });
}

/// The store blob of compiled-in `bytes` (mode 0444 plus `executable`),
/// created on first use like [`ensure_blob`]'s verified copy.
fn store_bytes(cas: &Path, bytes: &[u8], executable: u32) -> Result<PathBuf, String> {
    let input = Input {
        path: PathBuf::new(),
        digest: digest(bytes),
        size: bytes.len() as u64,
        executable,
        mode: 0o444 | executable,
    };
    let blob = blob_path(cas, &input);
    // Its path is used as an input from now on: marked before it is
    // validated, so that a concurrent collection keeps what was validated
    // (docs/CACHE_GC.md).
    crate::cache_gc::note_blob_used(&blob);
    if blob_valid(&blob, &input)? {
        return Ok(blob);
    }
    let candidate = temporary(cas, &input.digest.hex());
    crate::spawn_lock::exclusive(executable != 0, || write_file(&candidate, bytes, 0))?;
    set_mode(&candidate, blob_mode(&input))?;
    let state =
        fs::symlink_metadata(&candidate).map_err(|e| io_error("cannot inspect", &candidate, e))?;
    // (A candidate in `cas/` itself: never None.)
    if store_candidate(&candidate, &blob, || blob_valid(&blob, &input))? == Some(true) {
        // The bytes this process wrote.
        remember_created(&blob, &state, input.digest);
    }
    Ok(blob)
}

/// The content-addressed store of this invocation's remote downloads
/// (set once a spawn may use the remote cache): a blob already stored is
/// never fetched again, and a fetched blob is stored at once, so the same
/// digest in several outputs (the same file in two configurations' tree
/// artifacts, an output fetched again for a later consumer) crosses the
/// network once — Bazel's CombinedCache deduplicates in-flight downloads
/// (RemoteCacheClient's `downloadsInProgress`) and its output filesystem
/// keeps fetched files.
static DOWNLOAD_STORE: OnceLock<PathBuf> = OnceLock::new();

fn note_download_store(cache_root: &Path) {
    if DOWNLOAD_STORE.get().is_none() {
        let _ = DOWNLOAD_STORE.set(cache_root.join("cas"));
    }
}

/// The stored bytes of blob `hash` (`size` bytes) when this invocation's
/// store holds it (either mode); the caller verifies them.
pub(crate) fn stored_blob(hash: &str, size: u64) -> Option<Vec<u8>> {
    let cas = DOWNLOAD_STORE.get()?;
    let digest = Sha256Digest::from_hex(hash)?;
    for mode in [0o444, 0o555] {
        let blob = cas.join(format!("{digest}-{mode:o}"));
        if let Ok(metadata) = fs::symlink_metadata(&blob)
            && metadata.is_file()
            && metadata.size() == size
            && let Ok(bytes) = fs::read(&blob)
        {
            return Some(bytes);
        }
    }
    None
}

/// Stores downloaded (verified) bytes for [`stored_blob`]; best effort.
pub(crate) fn store_downloaded(bytes: &[u8]) {
    if let Some(cas) = DOWNLOAD_STORE.get() {
        let _ = store_bytes(cas, bytes, 0);
    }
}

/// `action` with its embedded inputs stored in the content-addressed store
/// `cas` and turned into ordinary inputs of their blobs (N41's
/// genrule-setup.sh, staged through N36's store like every input).
fn with_embedded_inputs(action: &Action, cas: &Path) -> Result<Action, String> {
    let mut action = action.clone();
    for (destination, bytes) in std::mem::take(&mut action.embedded_inputs) {
        let blob = store_bytes(cas, bytes, 0o111)?;
        embedded_blobs()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(blob.clone(), bytes);
        action.inputs.push((blob.into(), destination.into()));
    }
    Ok(action)
}

/// The blobs of compiled-in inputs with their bytes: such an input's path is
/// its blob, so one that vanished is stored again from them
/// ([`ensure_blob_hashed`]).
fn embedded_blobs() -> &'static Mutex<HashMap<PathBuf, &'static [u8]>> {
    static BLOBS: OnceLock<Mutex<HashMap<PathBuf, &'static [u8]>>> = OnceLock::new();
    BLOBS.get_or_init(Mutex::default)
}

/// The REAPI action of a prepared process action
/// (RemoteExecutionService.buildRemoteAction, crate::remote_cache): the argv,
/// [`resolved_environment`], the input root (every regular input file at its
/// execution path; tree inputs and source directories as their files,
/// without empty subdirectories, an empty one as an empty directory;
/// parameter files at their paths, ParamFileActionInput; every tree output
/// as an empty directory, MerkleTreeComputer's EmptyInputDirectory), the
/// declared outputs, the `Platform` and the timeout. Also returns where
/// each input blob's bytes are, for remote execution's uploads.
fn remote_action<'a>(
    action: &'a Action,
    prepared: &'a PreparedAction,
    output_paths: bool,
    platform: &[(String, String)],
) -> Result<
    (
        crate::remote_cache::RemoteAction,
        BTreeMap<crate::reapi::Digest, crate::remote_cache::BlobSource<'a>>,
    ),
    String,
> {
    use crate::remote_cache::{BlobSource, path_string};
    let file_digest = |input: &Input| crate::reapi::Digest {
        hash: input.digest.hex(),
        size: input.size,
    };
    let mut spec = crate::remote_cache::SpawnSpec::default();
    let mut blobs = BTreeMap::new();
    let mut add = |spec: &mut crate::remote_cache::SpawnSpec, path: String, input: &'a Input| {
        let digest = file_digest(input);
        blobs
            .entry(digest.clone())
            .or_insert(BlobSource::File(input.path.as_path()));
        spec.inputs.insert(path, digest);
    };
    for (path, staged) in &prepared.inputs {
        match staged {
            Staged::File(input) => add(&mut spec, path_string(path)?, input),
            Staged::Tree(tree) => {
                if tree.files.is_empty() {
                    spec.directories.insert(path_string(path)?);
                }
                for (name, input) in &tree.files {
                    add(&mut spec, path_string(&path.join(name))?, input);
                }
            }
            // MerkleTreeComputer.explodeDirectory (remote/merkletree/
            // MerkleTreeComputer.java:1113-1141): the files below a source
            // directory, symlinks followed, without empty directories; any
            // other entry (a dangling symlink) is `The file type of '...' is
            // not supported.`, which fails genuine's spawn, while native
            // runs it locally.
            Staged::SourceDirectory(directory) => {
                if let Some(link) = directory.dangling.keys().next() {
                    return Err(format!(
                        "The file type of '{}' is not supported.",
                        path.join(link).display()
                    ));
                }
                if directory.files.is_empty() {
                    spec.directories.insert(path_string(path)?);
                }
                for (name, input) in &directory.files {
                    add(&mut spec, path_string(&path.join(name))?, input);
                }
            }
            // MerkleTreeComputer (remote/merkletree/MerkleTreeComputer.java:
            // 651-662): a SymlinkNode with the link text.
            Staged::Symlink(text) => {
                let text = text
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 symlink target of '{}'", path.display()))?;
                spec.symlinks.insert(path_string(path)?, text.to_owned());
            }
        }
    }
    for (path, content) in &action.extra.param_files {
        let digest = crate::reapi::Digest::of(content);
        blobs
            .entry(digest.clone())
            .or_insert(BlobSource::Bytes(content.as_slice()));
        spec.inputs.insert(path_string(path)?, digest);
    }
    spec.outputs = action
        .outputs
        .iter()
        .map(|path| path_string(path))
        .collect::<Result<Vec<_>, _>>()?;
    for tree in &action.extra.tree_outputs {
        let tree = path_string(tree)?;
        spec.directories.insert(tree.clone());
        spec.output_directories.insert(tree);
    }
    spec.environment = resolved_environment(action)
        .into_iter()
        .map(|(name, value)| match value.into_string() {
            Ok(value) => Ok((name, value)),
            Err(_) => Err(format!(
                "non-UTF-8 value of {name} cannot enter a remote cache key"
            )),
        })
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    spec.arguments = arguments(action);
    spec.platform = platform.to_vec();
    // Spawns.getTimeout: the `timeout` execution requirement in seconds.
    spec.timeout_seconds = match action.extra.execution_info.get("timeout") {
        None => None,
        Some(text) => Some(
            text.parse::<i32>()
                .map_err(|_| "could not parse timeout".to_owned())?
                .max(0) as u64,
        ),
    };
    let (cacheable, executable) = remote_policy(action);
    spec.cacheable = cacheable;
    spec.may_be_executed_remotely = executable;
    spec.use_output_paths = output_paths;
    Ok((crate::remote_cache::remote_action_of(&spec)?, blobs))
}

/// The declared outputs of `action` for downloads.
fn declared_outputs(
    action: &Action,
) -> Result<Vec<(String, crate::remote_cache::OutputKind)>, String> {
    use crate::remote_cache::OutputKind;
    action
        .outputs
        .iter()
        .map(|path| {
            let kind = if action.extra.symlink_outputs.contains(path) {
                OutputKind::Symlink
            } else if action.extra.tree_outputs.contains(path) {
                OutputKind::Directory
            } else {
                OutputKind::File
            };
            Ok((crate::remote_cache::path_string(path)?, kind))
        })
        .collect()
}

/// How UploadManifest.addFiles (remote/UploadManifest.java:238-300) uploads
/// a symlink output: as a symlink with its text if it is relative or
/// dangling, as the file it resolves to if it is absolute (`None`: an
/// absolute symlink to a directory, uploaded as a directory, which the
/// native remote cache does not model).
fn symlink_upload(path: &Path) -> Result<Option<crate::remote_cache::Output>, String> {
    let text = fs::read_link(path).map_err(|e| io_error("cannot read link", path, e))?;
    let as_symlink = || {
        text.to_str()
            .map(|text| Some(crate::remote_cache::Output::Symlink(text.to_owned())))
            .ok_or_else(|| format!("non-UTF-8 symlink target of '{}'", path.display()))
    };
    if text.is_relative() {
        return as_symlink();
    }
    match fs::metadata(path) {
        Err(_) => as_symlink(),
        Ok(metadata) if metadata.is_file() => Ok(Some(crate::remote_cache::Output::File(
            crate::fd_budget::read(path).map_err(|e| io_error("cannot read output", path, e))?,
        ))),
        Ok(_) => Ok(None),
    }
}

/// How UploadManifest.DirectoryBuilder (remote/UploadManifest.java:
/// 470-548) uploads a tree artifact output: regular files with their
/// bytes, symlinks that are relative or dangling as symlinks, absolute ones
/// as the file or directory they resolve to, and every directory (empty
/// ones included). `None`: a special file, which genuine rejects
/// (`ILLEGAL_OUTPUT`) and the native profile keeps off the cache.
pub(crate) fn tree_upload(
    root: &Path,
) -> Result<Option<crate::remote_cache::DownloadedTree>, String> {
    fn visit(
        path: &Path,
        relative: &str,
        tree: &mut crate::remote_cache::DownloadedTree,
        depth: usize,
    ) -> Result<bool, String> {
        if depth > 4096 {
            return Err(format!("tree artifact {} is too deep", path.display()));
        }
        let entries = fs::read_dir(path).map_err(|e| io_error("cannot read directory", path, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io_error("cannot read directory", path, e))?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 file name in '{}'", path.display()))?;
            let child = entry.path();
            let child_relative = if relative.is_empty() {
                name.to_owned()
            } else {
                format!("{relative}/{name}")
            };
            let mut kind = entry
                .file_type()
                .map_err(|e| io_error("cannot inspect", &child, e))?;
            if kind.is_symlink() {
                let text =
                    fs::read_link(&child).map_err(|e| io_error("cannot read link", &child, e))?;
                match fs::metadata(&child) {
                    Ok(metadata) if text.is_absolute() => kind = metadata.file_type(),
                    _ => {
                        let text = text.to_str().ok_or_else(|| {
                            format!("non-UTF-8 symlink target of '{}'", child.display())
                        })?;
                        tree.symlinks.push((child_relative, text.to_owned()));
                        continue;
                    }
                }
            }
            if kind.is_dir() {
                tree.directories.push(child_relative.clone());
                if !visit(&child, &child_relative, tree, depth + 1)? {
                    return Ok(false);
                }
            } else if kind.is_file() {
                let bytes = crate::fd_budget::read(&child)
                    .map_err(|e| io_error("cannot read output", &child, e))?;
                tree.files.push((child_relative, bytes, true));
            } else {
                return Ok(false);
            }
        }
        Ok(true)
    }
    let mut tree = crate::remote_cache::DownloadedTree::default();
    Ok(visit(root, "", &mut tree, 0)?.then_some(tree))
}

/// Materializes one downloaded output at `path` in the execution root
/// (RemoteExecutionService.downloadOutputs and createSymlinks): a file
/// (executable like every remote output), a symlink with its text, or a
/// tree artifact's directories, files (with their executable bits) and
/// symlinks below the already created tree root. A missing output stays
/// missing (the publication reports it).
pub fn write_downloaded(
    path: &Path,
    output: &crate::remote_cache::Downloaded,
) -> Result<(), String> {
    use crate::remote_cache::Downloaded;
    match output {
        Downloaded::File(bytes) => write_executable_file(path, bytes, 0o111),
        Downloaded::Symlink(target) => std::os::unix::fs::symlink(target, path)
            .map_err(|e| io_error("cannot create symbolic link", path, e)),
        Downloaded::Directory(tree) => {
            ensure_directory(path)?;
            for directory in &tree.directories {
                validate_relative(Path::new(directory))?;
                ensure_directory(&path.join(directory))?;
            }
            for (name, bytes, executable) in &tree.files {
                validate_relative(Path::new(name))?;
                let file = path.join(name);
                if let Some(parent) = file.parent() {
                    ensure_directory(parent)?;
                }
                write_executable_file(&file, bytes, if *executable { 0o111 } else { 0 })?;
            }
            for (name, target) in &tree.symlinks {
                validate_relative(Path::new(name))?;
                let link = path.join(name);
                if let Some(parent) = link.parent() {
                    ensure_directory(parent)?;
                }
                std::os::unix::fs::symlink(target, &link)
                    .map_err(|e| io_error("cannot create symbolic link", &link, e))?;
            }
            Ok(())
        }
        // Missing stays missing (the publication reports it); a
        // remote-only file is published as metadata.
        Downloaded::Missing | Downloaded::Remote(_) => Ok(()),
    }
}

/// A successful action's recorded output: `INFO: From DESCRIPTION:` with
/// it (crate::action_console, subject to the output filters).
fn replay_logs(action: &Action, stdout: &[u8], stderr: &[u8]) {
    crate::action_console::report_output(
        action,
        crate::action_console::Logs::of(&action.id, stdout, stderr),
    );
}

/// The outputs of a spawn that ran remotely or hit the remote cache.
struct RemoteDone {
    outputs: Vec<crate::remote_cache::Downloaded>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// A cache hit (GetActionResult, or an ExecuteResponse with
    /// `cached_result`): counted as a remote cache hit.
    cached: bool,
    /// The hit came from the `--disk_cache` (runner `disk cache hit`).
    disk: bool,
}

/// How a remote spawn ended.
enum RemoteRun {
    Done(RemoteDone),
    /// `--remote_local_fallback`: run it with the local strategy (and
    /// upload the result like RemoteSpawnRunner.execLocallyAndUpload).
    Fallback,
}

/// How [`remote_spawn`] ended.
pub enum RemoteSpawn {
    /// The downloaded result (any exit code) and whether it was a cache hit.
    Done {
        result: crate::remote_cache::DownloadedResult,
        cached: bool,
    },
    /// `--remote_local_fallback` after a failure.
    Fallback,
    /// An execution timeout (ExecutionStatusException.isExecutionTimeout:
    /// RemoteSpawnRunner.handleError's TIMEOUT result).
    Timeout,
    /// RemoteSpawnRunner.handleError's failure: `(Exit 34): MESSAGE`
    /// (ExitCode.REMOTE_ERROR, Utils.grpcAwareErrorMessage).
    Failed(String),
}

/// RemoteSpawnRunner.maybeGetMissingMandatoryOutput: a declared output the
/// result lacks.
fn missing_mandatory(
    result: &crate::reapi::ActionResult,
    declared: &[(String, crate::remote_cache::OutputKind)],
) -> bool {
    declared.iter().any(|(path, _)| {
        !result.output_files.iter().any(|file| &file.path == path)
            && !result.output_symlinks.iter().any(|link| &link.path == path)
            && !result
                .output_directories
                .iter()
                .any(|directory| &directory.path == path)
    })
}

/// RemoteSpawnRunner.exec (remote/RemoteSpawnRunner.java:175-380) for one
/// spawn: the remote cache lookup (with `--remote_accept_cached` for a
/// remotely `cacheable` spawn), then, retried by the ExecuteRetrier
/// (RetryInfo details, FAILED_PRECONDITION with MISSING violations, lost
/// output blobs), the input upload (forced after the first attempt),
/// Execute (with `skip_cache_lookup` once a cached result was unusable) and
/// the output download. `mandatory`: every declared output must be in a
/// usable cached result (a build action's; a test spawn declares none
/// mandatory). A failure falls back to local execution with
/// `--remote_local_fallback` (never for an execution timeout), else is
/// [`RemoteSpawn::Failed`]; `Err` is a credential helper or capability
/// failure, which never falls back. `cancel` is the interrupt of a failed
/// build (crate::interrupt): the Execute call ends, the error is
/// [`crate::interrupt::interrupted`].
#[allow(clippy::too_many_arguments)]
pub fn remote_spawn(
    remote: &crate::remote_cache::RemoteCache,
    spec: &crate::remote_cache::RemoteAction,
    blobs: &BTreeMap<crate::reapi::Digest, crate::remote_cache::BlobSource<'_>>,
    declared: &[(String, crate::remote_cache::OutputKind)],
    cacheable: bool,
    mandatory: bool,
    stay_remote: &dyn Fn(usize) -> bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<RemoteSpawn, String> {
    use crate::remote_cache::CacheError;
    use crate::remote_execution::ExecError;
    let executor = remote
        .executor()
        .ok_or("remote execution without an executor")?;
    let key = &spec.key;
    let missing =
        |result: &crate::reapi::ActionResult| mandatory && missing_mandatory(result, declared);
    // The input root's Directory blobs, the Action and the Command
    // (uploadInputsIfNotPresent's additionalInputs) join the input files.
    let mut blobs = blobs.clone();
    for (digest, directory) in &spec.directories {
        blobs
            .entry(digest.clone())
            .or_insert(crate::remote_cache::BlobSource::Bytes(directory));
    }
    blobs
        .entry(spec.key.clone())
        .or_insert(crate::remote_cache::BlobSource::Bytes(&spec.action));
    blobs
        .entry(spec.command_digest.clone())
        .or_insert(crate::remote_cache::BlobSource::Bytes(&spec.command));
    let blobs = &blobs;
    // execLocallyAndUploadOrFail.
    let fail = |error: ExecError| -> Result<RemoteSpawn, String> {
        if remote.local_fallback && !error.is_execution_timeout() {
            return Ok(RemoteSpawn::Fallback);
        }
        if error.is_execution_timeout() {
            if let ExecError::Execution {
                response: Some(response),
                ..
            } = &error
                && remote.print_execution_messages.should_print(false)
                && !response.message.is_empty()
            {
                crate::note!("Remote server execution message: {}", response.message);
            }
            remote.count_execution();
            return Ok(RemoteSpawn::Timeout);
        }
        crate::remote_cache::note_remote_failure();
        Ok(RemoteSpawn::Failed(format!(
            "(Exit 34): {}",
            error.message()
        )))
    };
    let cache_error = |error: CacheError| -> Result<Result<RemoteSpawn, String>, String> {
        match error {
            // Utils.createExecExceptionForCredentialHelperException.
            CacheError::Credentials(error) => Err(format!(
                "Exec failed due to CredentialHelperException: {error}"
            )),
            CacheError::Capabilities(error) => Err(error),
            CacheError::Other(message) => Ok(fail(ExecError::Io(message))),
        }
    };
    let mut accept_cached = remote.accept_cached && cacheable;
    if accept_cached {
        match remote.cached_result(key) {
            Ok(Some(result)) if result.exit_code == 0 && !missing(&result) => {
                match remote.download(&result, declared, key, stay_remote, false) {
                    Ok(Some(downloaded)) => {
                        remote.count_hit();
                        return Ok(RemoteSpawn::Done {
                            result: downloaded,
                            cached: true,
                        });
                    }
                    // A lost output blob: execute instead.
                    Ok(None) => accept_cached = false,
                    Err(error) => return cache_error(error)?,
                }
            }
            // Failed actions are cache misses (flaky tests).
            Ok(Some(_)) => accept_cached = false,
            Ok(None) => {}
            Err(error) => return cache_error(error)?,
        }
    }
    // One attempt's failure: retried after the delay (ExecuteRetrier's
    // transient classification), or final.
    enum Failed {
        Retry(ExecError, std::time::Duration),
        Final(ExecError),
        Credentials(String),
    }
    let mut use_cached = accept_cached;
    let mut force = false;
    let mut retries = 0u32;
    let max_retries = executor.retries();
    loop {
        let attempt = (|| -> Result<(crate::remote_cache::DownloadedResult, bool), Failed> {
            let upload_force = std::mem::replace(&mut force, true);
            remote
                .ensure_inputs_present(blobs, key, upload_force)
                .map_err(|error| match error {
                    CacheError::Credentials(error) => Failed::Credentials(format!(
                        "Exec failed due to CredentialHelperException: {error}"
                    )),
                    error => Failed::Final(ExecError::Io(error.to_string())),
                })?;
            let request = crate::remote_execution::execute_request(
                executor.instance_name(),
                key,
                !use_cached,
            );
            let response = crate::remote_execution::execute(executor, &request, &key.hash, cancel)
                .map_err(|error| match error.retry_delay() {
                    Some(delay) => Failed::Retry(error, delay),
                    None => Failed::Final(error),
                })?;
            let result =
                crate::reapi::ActionResult::decode(response.result.as_deref().unwrap_or(&[]))
                    .map_err(|error| Failed::Final(ExecError::Io(error)))?;
            if response.cached_result && (result.exit_code != 0 || missing(&result)) {
                // Retried with forced execution (a NOT_FOUND with RetryInfo).
                use_cached = false;
                return Err(Failed::Retry(
                    ExecError::Io("the cached result of the remote executor is unusable".into()),
                    std::time::Duration::ZERO,
                ));
            }
            if remote
                .print_execution_messages
                .should_print(result.exit_code == 0)
                && !response.message.is_empty()
            {
                crate::note!("Remote server execution message: {}", response.message);
            }
            match remote.download(&result, declared, key, stay_remote, !response.cached_result) {
                Ok(Some(downloaded)) => Ok((downloaded, response.cached_result)),
                // A BulkTransferException of CacheNotFoundExceptions:
                // retried without cached results.
                Ok(None) => {
                    use_cached = false;
                    Err(Failed::Retry(
                        ExecError::Io(format!(
                            "Failed to fetch the outputs of {} because they do not exist remotely.",
                            key.hash
                        )),
                        std::time::Duration::ZERO,
                    ))
                }
                Err(CacheError::Credentials(error)) => Err(Failed::Credentials(format!(
                    "Exec failed due to CredentialHelperException: {error}"
                ))),
                Err(error) => Err(Failed::Final(ExecError::Io(error.to_string()))),
            }
        })();
        // Interrupted (the build failed meanwhile, crate::interrupt): no
        // retry, no local fallback, no failure of its own.
        if attempt.is_err()
            && cancel.is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err(crate::interrupt::interrupted(""));
        }
        match attempt {
            Ok((result, cached)) => {
                if cached {
                    remote.count_hit();
                } else {
                    remote.count_execution();
                }
                return Ok(RemoteSpawn::Done { result, cached });
            }
            Err(Failed::Credentials(message)) => return Err(message),
            Err(Failed::Retry(_, delay)) if retries < max_retries => {
                retries += 1;
                std::thread::sleep(delay);
            }
            Err(Failed::Retry(error, _) | Failed::Final(error)) => return fail(error),
        }
    }
}

/// [`remote_spawn`] for a build action: a non-zero exit fails it like a
/// local spawn's, an execution timeout with `(Exit 142)`. `action` is the
/// executed spawn (a mapped action's mapped spawn, crate::path_mapping),
/// `outputs` the action's own output paths (`--remote_download_regex`
/// matches them).
fn run_remotely(
    remote: &crate::remote_cache::RemoteCache,
    (action, outputs): (&Action, &[PathBuf]),
    spec: &crate::remote_cache::RemoteAction,
    blobs: &BTreeMap<crate::reapi::Digest, crate::remote_cache::BlobSource<'_>>,
    execroot: &Path,
) -> Result<RemoteRun, String> {
    let declared = declared_outputs(action)?;
    let failure = format!("action '{}'", action.id);
    let stay_remote = |index: usize| output_may_stay_remote(action, index, &outputs[index]);
    match remote_spawn(
        remote,
        spec,
        blobs,
        &declared,
        remote_policy(action).0,
        true,
        &stay_remote,
        action
            .execution_cancel
            .as_ref()
            .map(|interrupt| interrupt.flag()),
    )? {
        RemoteSpawn::Fallback => Ok(RemoteRun::Fallback),
        RemoteSpawn::Failed(message) => Err(format!("{failure} failed: {message}")),
        RemoteSpawn::Timeout => Err(format!(
            "{failure} failed: (Exit 142): remote spawn timed out (failed due to timeout.)"
        )),
        RemoteSpawn::Done { result, .. } if result.exit_code != 0 => {
            Err(crate::action_console::spawn_failure(
                action,
                result.exit_code,
                execroot,
                false,
                crate::action_console::Logs::of(&action.id, &result.stdout, &result.stderr),
            ))
        }
        RemoteSpawn::Done { result, cached } => Ok(RemoteRun::Done(RemoteDone {
            disk: false,
            outputs: result.outputs,
            stdout: result.stdout,
            stderr: result.stderr,
            cached,
        })),
    }
}

/// An action no requested strategy can execute (crate::sandbox::resolve):
/// SpawnStrategyResolver.resolve's NO_USABLE_STRATEGY_FOUND fails the
/// action before anything runs, reported like any action failure
/// (`ERROR: LOCATION: DESCRIPTION failed: MESSAGE`, B104).
fn refused(action: &Action, error: &str) -> String {
    crate::action_console::report_failure(action, error, crate::action_console::Logs::none())
}

/// Build without the Bytes (crate::remote_outputs): whether output `index`
/// (`name`) of `action` may stay remote-only. Never the `.jdeps` a native
/// Java action unmaps after a mapped spawn (crate::path_mapping): a cache
/// hit's is rewritten locally, like genuine's inline `.jdeps` outputs.
fn output_may_stay_remote(action: &Action, index: usize, name: &Path) -> bool {
    let unmapped = action
        .extra
        .path_mapping
        .as_deref()
        .and_then(|mapping| mapping.rewrite_jdeps.as_deref())
        .is_some_and(|jdeps| Path::new(jdeps) == name);
    !unmapped && crate::remote_outputs::may_stay_remote(&action.id, index, name)
}

/// [`execute`] with an explicit remote cache (RemoteSpawnCache.lookup/store,
/// remote/RemoteSpawnCache.java:85-305): after the native cache, process
/// actions consult the remote cache (`--remote_accept_cached`) and upload a
/// successful local execution (`--remote_upload_local_results`). Writes and
/// native transforms never use it (FileWriteAction is not a spawn). A hit's
/// outputs are written into the execution root and published through the
/// content-addressed store like executed outputs. Credential helper failures
/// fail the action; other cache failures are warnings and the action runs
/// locally.
pub fn execute_with_remote(
    cache_root: &Path,
    action: &Action,
    remote: Option<&crate::remote_cache::RemoteCache>,
) -> Result<ActionResult, String> {
    execute_with_remote_inner(cache_root, action, remote, false)
}

fn execute_with_remote_inner(
    cache_root: &Path,
    action: &Action,
    remote: Option<&crate::remote_cache::RemoteCache>,
    mut validated: bool,
) -> Result<ActionResult, String> {
    // Java protocol capability selection precedes terminal cache lookup too:
    // an explicitly requested unsupported backend must not appear supported
    // merely because a previous local invocation populated the cache.
    let java_strategy = if action.extra.java_compile.is_some() {
        let mut info = action.execution_info.clone();
        info.extend(action.extra.execution_info.keys().cloned());
        // WorkerSpawnRunner.canExec: JavaBuilder/Turbine spawns have tool
        // files (the compiler and its runtime).
        let can_worker =
            crate::worker::can_exec(&action.extra.mnemonic, &action.extra.execution_info, true);
        let strategy = crate::sandbox::resolve(&action.extra.mnemonic, &info, can_worker)
            .map_err(|error| refused(action, &error))?;
        if strategy == crate::sandbox::Strategy::Remote {
            return Err("JavaBuilder reduced/fallback remote execution is not implemented in the native profile".into());
        }
        Some(strategy)
    } else {
        None
    };
    // Each Java compilation attempt is its own spawn for the remote/disk
    // spawn cache (crate::action::java); the action itself is not.
    let java_remote = remote.filter(|_| java_strategy.is_some());
    let remote = if java_strategy.is_some() {
        None
    } else {
        remote
    };
    if remote.is_some() {
        note_download_store(cache_root);
    }
    let embedded;
    let action = if action.embedded_inputs.is_empty() {
        action
    } else {
        // Compiled-in inputs live in the store: validate first, then create
        // the cache to store them.
        if validated {
            debug_assert!(validate_structure(action).is_ok());
        } else {
            validate_structure(action)?;
            validated = true;
        }
        let (_, cas) = cache_store(cache_root)?;
        embedded = with_embedded_inputs(action, &cas)?;
        &embedded
    };
    let mut clock = std::time::Instant::now();
    let existing = ensured_cache(cache_root)
        .map(|directories| directories.root.clone())
        .or_else(|| fs::canonicalize(cache_root).ok());
    count_check(0, &mut clock);
    let prepared = prepare_inner(action, existing.as_deref(), validated)?;
    count_check(1, &mut clock);
    // A path-mapped Java compilation cannot run standalone
    // (LocalSpawnRunner.canExec); a worker runs it sandboxed (crate::worker).
    let java_strategy = match java_strategy {
        Some(_) if prepared.mapped => {
            let mut info = action.execution_info.clone();
            info.extend(action.extra.execution_info.keys().cloned());
            let can_worker =
                crate::worker::can_exec(&action.extra.mnemonic, &action.extra.execution_info, true);
            let strategy =
                crate::sandbox::resolve_mapped(&action.extra.mnemonic, &info, can_worker, true)
                    .map_err(|error| refused(action, &error))?;
            if strategy == crate::sandbox::Strategy::Remote {
                return Err("JavaBuilder reduced/fallback remote execution is not implemented in the native profile".into());
            }
            Some(strategy)
        }
        strategy => strategy,
    };
    // The spawn that executes (crate::path_mapping): the action itself, or
    // its path-mapped spawn, whose inputs are staged and whose outputs are
    // produced at mapped paths; the entry publishes the outputs at their
    // own paths ([`mapped_spawn`]).
    let mapped_view = if prepared.mapped {
        Some(mapped_spawn(action, &prepared)?)
    } else {
        None
    };
    let (spawn, spawn_prepared) = match &mapped_view {
        Some((spawn, prepared)) => (spawn, prepared),
        None => (action, &prepared),
    };
    // Where the spawn produces an output of the action.
    let spawn_path = |name: &Path| -> PathBuf {
        if prepared.mapped {
            crate::path_mapping::strip_path(name).into_owned()
        } else {
            name.to_path_buf()
        }
    };
    let (outputs, key) = (&prepared.outputs, &prepared.key);
    let inputs = &spawn_prepared.inputs;
    let directories = ensure_cache(cache_root)?;
    let CacheDirectories {
        root,
        actions,
        locks,
        work: work_parent,
        cas,
        locks_fd,
    } = &*directories;
    let (root, cas): (&Path, &Path) = (root, cas);
    count_check(0, &mut clock);
    let cached = actions.join(key);
    let result = |listings: BTreeMap<PathBuf, Vec<PathBuf>>, cache_hit: bool, remote_hit: bool| {
        ActionResult {
            outputs: action
                .outputs
                .iter()
                .map(|p| cached.join("outputs").join(p))
                .collect(),
            cache_hit,
            remote_hit,
            remote_executed: false,
            runner: None,
            additional_spawns: 0,
            critical: std::time::Duration::ZERO,
            trees: action
                .outputs
                .iter()
                .enumerate()
                .filter_map(|(index, name)| Some((index, listings.get(name)?.clone())))
                .collect(),
        }
    };
    // A valid entry needs no exclusive lock: entries are published by an
    // atomic rename and only ever removed, so a check that finds every
    // output valid found one complete entry (a check racing a removal fails
    // and takes the lock below). The exclusive lock serializes checking and
    // executing one key across processes; stamps to record
    // (crate::action::tree_stamps) are written under it. This first check
    // holds the lock shared (tried only: when someone holds it exclusively,
    // the locked path below waits): the check marks the entry used before
    // it validates it (crate::cache_gc::note_used), atomically with respect
    // to a concurrent collection, which removes an entry only under the
    // lock held exclusively and only while its mark shows no live command
    // used it (docs/CACHE_GC.md, the use protocol).
    // Build without the Bytes: which outputs may stay remote-only
    // (crate::remote_outputs, by declaration index).
    let stay_remote = |name: &Path| -> bool {
        action
            .outputs
            .iter()
            .position(|output| output == name)
            .is_some_and(|index| output_may_stay_remote(action, index, name))
    };
    let lock_path = locks.join(format!("{key}.lock"));
    // Read-only and never created here (the cheapest open): without the
    // file, the locked path below creates it (a collector creates it too).
    // Only Linux has concurrent collections (they need /proc/locks).
    let shared_check = locks_fd
        .as_ref()
        .filter(|_| cfg!(target_os = "linux"))
        .and_then(|directory| {
            rustix::fs::openat(
                directory,
                format!("{key}.lock"),
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .ok()
        })
        .map(File::from)
        .filter(|lock| FileExt::try_lock_shared(lock).is_ok());
    if let Some(shared_lock) = shared_check {
        let valid = cache_valid(
            &cached,
            key,
            outputs,
            (&action.extra.tree_outputs, &action.extra.symlink_outputs),
            root,
            false,
            &stay_remote,
        );
        drop(HeldLock::new(shared_lock));
        if let Some((listings, false)) = valid {
            count_check(3, &mut clock);
            CHECKS[4].fetch_add(1, Ordering::Relaxed);
            return Ok(result(listings, true, false));
        }
    }
    count_check(3, &mut clock);
    // Released after the lock (declared before it): the descriptors this
    // action holds from here on fit the open-file limit (crate::fd_budget).
    let _slot = crate::fd_budget::action_slot();
    let lock = match open_lock(&lock_path) {
        // The cache was removed since this process ensured its directories
        // (only tests do that): create them again.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            forget_ensured_cache(cache_root);
            ensure_cache(cache_root)?;
            open_lock(&lock_path)
        }
        opened => opened,
    };
    // Locks are never unlinked: removing a held lock would permit two distinct
    // inodes (and thus two owners) for the same action key.
    let lock = match lock {
        Err(error) if not_a_lock_file(&error) => None,
        opened => Some(opened.map_err(|e| io_error("cannot open lock", &lock_path, e))?),
    }
    .filter(|lock| lock.metadata().is_ok_and(|metadata| metadata.is_file()));
    let Some(lock) = lock else {
        return Err(format!(
            "expected regular lock file: '{}'",
            lock_path.display()
        ));
    };
    FileExt::lock_exclusive(&lock).map_err(|e| io_error("cannot lock", &lock_path, e))?;
    // Released on every success/error path ([`HeldLock`]).
    let _lock = HeldLock::new(lock);
    count_check(2, &mut clock);
    if let Some((listings, _)) = cache_valid(
        &cached,
        key,
        outputs,
        (&action.extra.tree_outputs, &action.extra.symlink_outputs),
        root,
        true,
        &stay_remote,
    ) {
        count_check(3, &mut clock);
        CHECKS[4].fetch_add(1, Ordering::Relaxed);
        return Ok(result(listings, true, false));
    }
    count_check(3, &mut clock);
    // SkyframeActionExecutor.executeAction (:646-656): an action the
    // action cache misses must not run under --check_up_to_date.
    if CHECK_UP_TO_DATE.load(Ordering::Relaxed) {
        return Err(format!(
            "action '{}' is not up-to-date",
            crate::action_console::describe(action)
        ));
    }
    CHECKS[5].fetch_add(1, Ordering::Relaxed);
    // This entry's trees and files are no longer what the memos hold: they
    // are removed now and published again below.
    forget_trees(&cached);
    forget_outputs(&cached);
    forget_published(&cached);
    crate::remote_outputs::forget_entry(&cached);
    remove_stale(&cached)?;
    let mut work: Option<WorkDir> = None;
    let tmp = local_tmpdir();
    let process = action.write.is_none() && action.extra.transform.is_none();
    let module = remote;
    // The execution info merges the rule tags with the spawn's
    // execution_requirements map, exactly like remote_policy
    // (crate::action::remote_policy).
    let execution_info = {
        let mut merged = action.execution_info.clone();
        merged.extend(action.extra.execution_info.keys().cloned());
        merged
    };
    // With a remote executor the strategy is resolved first: the `remote`
    // strategy does its own cache lookup (RemoteSpawnRunner.handlesCaching)
    // and the remote cache serves the other strategies' spawns
    // (RemoteSpawnCache).
    let can_worker = process
        && java_strategy.is_none()
        && crate::worker::can_exec(
            &action.extra.mnemonic,
            &action.extra.execution_info,
            action.executable_file,
        );
    let early_strategy = match module {
        Some(module) if process && module.executor().is_some() => Some(
            crate::sandbox::resolve_mapped(
                &action.extra.mnemonic,
                &execution_info,
                can_worker,
                prepared.mapped,
            )
            .map_err(|error| refused(action, &error))?,
        ),
        _ => None,
    };
    let mut remote_exec = early_strategy == Some(crate::sandbox::Strategy::Remote);
    // The remote cache applies to cacheable process actions only
    // (RemoteSpawnCache.java:85-92).
    // The read and write policies of the spawn cache (the remote cache for
    // remotely cacheable spawns, the `--disk_cache` for cacheable ones).
    let (read, write) = match module {
        Some(module) if process => {
            let (remotely, _) = remote_policy(action);
            let cacheable = may_be_cached(action);
            (
                module.read_policy(cacheable, remotely),
                module.write_policy(cacheable, remotely),
            )
        }
        _ => Default::default(),
    };
    let remote = if remote_exec {
        module
    } else {
        module.filter(|_| process && (read.any() || write.any()))
    };
    // Tree artifact outputs use ActionResult.output_directories and their
    // `Tree` (UploadManifest.addDirectory; downloaded like
    // RemoteExecutionService.downloadOutputs).
    let unsupported = action.remote_unsupported.as_deref();
    let remote = match (remote, unsupported) {
        (Some(_), Some(reason)) => {
            crate::remote_cache::warn(&crate::remote_cache::CacheError::Other(format!(
                "not used for {reason}"
            )));
            None
        }
        (remote, _) => remote,
    };
    // The gRPC capability check precedes the key (initUseOutputPaths); its
    // failure fails the action (RemoteSpawnCache.java:189-197).
    let output_paths = match remote.map(|remote| remote.output_paths()) {
        Some(Err(crate::remote_cache::CacheError::Capabilities(error))) => return Err(error),
        Some(Err(error)) => return Err(error.to_string()),
        Some(Ok(output_paths)) => output_paths,
        None => true,
    };
    // PlatformUtils.getPlatformProto: the spawn's Platform, with
    // `--remote_default_exec_properties` (a parse failure fails the spawn).
    let platform = match remote {
        Some(remote) => crate::remote_execution::platform_properties(
            &action.remote_platform,
            &remote.default_exec_properties,
        )
        .map_err(|error| format!("action '{}': {error}", action.id))?,
        None => Vec::new(),
    };
    let remote_spec = match remote {
        Some(_) => match remote_action(spawn, spawn_prepared, output_paths, &platform) {
            Ok(spec) => Some(spec),
            Err(reason) => {
                crate::remote_cache::warn(&crate::remote_cache::CacheError::Other(format!(
                    "not used for {}: {reason}",
                    action.id
                )));
                None
            }
        },
        None => None,
    };
    let remote = remote.filter(|_| remote_spec.is_some());
    remote_exec &= remote.is_some();
    let mut remote_hit: Option<RemoteDone> = None;
    // `--remote_local_fallback` after a failed remote execution.
    let mut fallback = false;
    if remote_exec && let (Some(remote), Some((spec, blobs))) = (remote, &remote_spec) {
        let fresh = fresh_work(work_parent, key)?;
        let execroot = fresh.0.join("execroot");
        ensure_directory(&execroot)?;
        work = Some(fresh);
        match run_remotely(remote, (spawn, &action.outputs), spec, blobs, &execroot)? {
            RemoteRun::Done(done) => remote_hit = Some(done),
            RemoteRun::Fallback => fallback = true,
        }
    } else if let (Some(remote), Some((spec, _))) = (remote, &remote_spec)
        && read.any()
    {
        let declared = declared_outputs(spawn)?;
        let stay_remote =
            |index: usize| output_may_stay_remote(action, index, &action.outputs[index]);
        match remote.lookup(spec, &declared, &stay_remote, read, write) {
            Ok(hit) => {
                remote_hit = hit.map(|hit| RemoteDone {
                    disk: hit.source == crate::remote_cache::CacheSource::Disk,
                    outputs: hit
                        .outputs
                        .into_iter()
                        .map(|output| match output {
                            crate::remote_cache::Output::File(bytes) => {
                                crate::remote_cache::Downloaded::File(bytes)
                            }
                            crate::remote_cache::Output::Symlink(target) => {
                                crate::remote_cache::Downloaded::Symlink(target)
                            }
                            crate::remote_cache::Output::Remote(digest) => {
                                crate::remote_cache::Downloaded::Remote(digest)
                            }
                            crate::remote_cache::Output::Directory(tree) => {
                                crate::remote_cache::Downloaded::Directory(tree)
                            }
                        })
                        .collect(),
                    stdout: hit.stdout,
                    stderr: hit.stderr,
                    cached: true,
                })
            }
            Err(crate::remote_cache::CacheError::Credentials(error)) => {
                // Utils.createExecExceptionForCredentialHelperException
                // (remote/util/Utils.java:637-648) and its cause.
                return Err(format!(
                    "Exec failed due to CredentialHelperException: {error}"
                ));
            }
            Err(error) => crate::remote_cache::warn(&error),
        }
    }
    // A local fallback uploads like RemoteSpawnRunner.execLocallyAndUpload
    // (the write policy: a remotely cacheable spawn).
    let remote = remote.filter(|_| !remote_exec || (fallback && remote_policy(action).0));
    let remote_spec = remote_spec.map(|(spec, _)| spec);
    // The spawn strategy (N59): the highest-priority strategy that can
    // execute this spawn (SpawnStrategyResolver.resolveOne), resolved per
    // action from its mnemonic before anything is staged — a worker spawn
    // (crate::worker) stages into its worker's working directory. The
    // strategy never changes the action key: a cache entry produced
    // sandboxed, by a worker or standalone satisfies any request, like
    // Bazel's action cache. The execution info merges the rule tags with
    // the spawn's execution_requirements map, exactly like remote_policy
    // (crate::action::remote_policy).
    let mut spawn_strategy = None;
    let mut worker: Option<(crate::worker::Lease, Vec<String>)> = None;
    if process && remote_hit.is_none() {
        // A failed remote spawn falls back to
        // `--remote_local_fallback_strategy`, `local` (standalone).
        let strategy = match early_strategy {
            // A path-mapped spawn cannot run unsandboxed in the execution
            // root (LocalSpawnRunner.canExec).
            _ if fallback && prepared.mapped => {
                return Err(format!(
                    "action '{}': {} spawn, which requires sandboxing due to path mapping, cannot fall back to local execution",
                    action.id, action.extra.mnemonic
                ));
            }
            _ if fallback => crate::sandbox::Strategy::Standalone,
            Some(strategy) => strategy,
            None if java_strategy.is_some() => java_strategy.expect("checked Java strategy"),
            None => crate::sandbox::resolve_mapped(
                &action.extra.mnemonic,
                &execution_info,
                can_worker,
                prepared.mapped,
            )
            .map_err(|error| refused(action, &error))?,
        };
        if strategy == crate::sandbox::Strategy::Worker && java_strategy.is_none() {
            // WorkerParser.compute: the worker key's environment is the
            // spawn's with the local TMPDIR (PosixLocalEnvProvider).
            let mut environment = resolved_environment(action);
            environment.insert("TMPDIR".into(), tmp.clone().into_os_string());
            let config = crate::worker::parse(
                &action.extra.mnemonic,
                &arguments(spawn),
                environment,
                &action.extra.execution_info,
                prepared.mapped,
            )
            .map_err(|error| {
                if error.environmental {
                    // Genuine's IOException class: exit code 36.
                    crate::sandbox::note_setup_failure();
                }
                format!("action '{}' failed: {}", action.id, error.message)
            })?;
            let lease = crate::worker::acquire(work_parent, config.key)
                .map_err(|error| format!("action '{}' failed: {error}", action.id))?;
            // The previous request's inputs and outputs go; the worker
            // process keeps its working directory (its cwd).
            clear_directory(lease.execroot())?;
            worker = Some((lease, config.flag_files));
        }
        spawn_strategy = Some((strategy, execution_info.clone()));
    }
    // Only a process reads its inputs through the execution root; native
    // writes and transforms read the verified input files directly, and a
    // remote hit runs nothing — unless a downloaded tree artifact holds
    // symlinks: their targets may be inputs (an OCI layout's blobs link
    // to its layers), which genuine's execution root always holds.
    let hit_links = remote_hit.as_ref().is_some_and(|hit| {
        hit.outputs.iter().any(|output| {
            matches!(output, crate::remote_cache::Downloaded::Directory(tree) if !tree.symlinks.is_empty())
        })
    });
    // A local process action's execution root is reused (reuse): a
    // stashed one of its mnemonic, reconciled with its inputs, replaces the
    // fresh one; it is stashed again when the action succeeds.
    // A spawn running in a sandbox (not a worker's: genuine's sandboxed
    // workers stage like its sandboxes, WorkerExecRoot, which is not
    // modelled).
    let sandboxed_spawn = remote_hit.is_none()
        && worker.is_none()
        && matches!(
            spawn_strategy,
            Some((
                crate::sandbox::Strategy::Sandboxed | crate::sandbox::Strategy::ProcessWrapper,
                _
            ))
        );
    // Genuine's sandboxes link a source directory input (B40); its local
    // execution shows the execution root's real directory, which the
    // native staged directory stands for.
    let link_source_directories = sandboxed_spawn && !action.extra.source_directories.is_empty();
    // Genuine's sandboxes present a tree input as its files, and a tree
    // without files as the published read-only tree (B105,
    // stage_sandboxed_tree); its local execution shows the published tree.
    let sandboxed_trees = sandboxed_spawn;
    // The roots a sandboxed spawn may write besides its execution root: no
    // source below one is linked live (live_link_allowed).
    let live_excluded = match (&spawn_strategy, &worker) {
        (Some((crate::sandbox::Strategy::Sandboxed, _)), _) => {
            crate::sandbox::writable_roots(Path::new(""), &tmp, &resolved_environment(action))
        }
        (_, Some((lease, _))) if lease.sandboxed() => {
            crate::sandbox::writable_roots(lease.execroot(), &tmp, &resolved_environment(action))
        }
        _ => Vec::new(),
    };
    // A standalone spawn runs in the persistent execution root (B103,
    // crate::execroot, local_execroot): its inputs are placed there and
    // verified; it falls back to a work directory only when X cannot
    // present an input.
    let local = match (&spawn_strategy, &worker) {
        (Some((crate::sandbox::Strategy::Standalone, _)), None)
            if process && remote_hit.is_none() && java_strategy.is_none() && !prepared.mapped =>
        {
            match crate::execroot::current() {
                Some(local) => {
                    local_execroot::materialize_inputs(&local, cas, root, spawn, inputs)?
                        .map(|staging| (local, staging))
                }
                None => None,
            }
        }
        _ => None,
    };
    let (local, local_staging) = match local {
        Some((local, staging)) => (Some(local), Some(staging)),
        None => (None, None),
    };
    let reusable = process
        && local.is_none()
        && worker.is_none()
        && remote_hit.is_none()
        && java_strategy.is_none()
        && !crate::sandbox::debug()
        && match spawn_strategy {
            Some((
                crate::sandbox::Strategy::ProcessWrapper | crate::sandbox::Strategy::Standalone,
                _,
            )) => true,
            // The Landlock sandbox sets nothing up in the work directory;
            // the namespace sandbox mounts below it.
            Some((crate::sandbox::Strategy::Sandboxed, _)) => {
                crate::sandbox::backend() == crate::sandbox::Backend::Landlock
            }
            _ => false,
        }
        && reuse::enabled(cache_root);
    let mut kept = None;
    sandbox_prof::spawn_reset();
    SPAWN_PARTS.with(|parts| *parts.borrow_mut() = [0; 14]);
    let spawn_clock = std::time::Instant::now();
    let mut spawn_kept = 0usize;
    let take_since = std::time::Instant::now();
    let taken_stash = if reusable {
        reuse::take(cache_root, &action.extra.mnemonic, &action.id)
    } else {
        None
    };
    if reusable {
        sandbox_prof::add(sandbox_prof::TAKE, take_since);
    }
    if let Some(stash) = taken_stash {
        let mut clock = std::time::Instant::now();
        let stashed = stash.work.clone();
        let stashed_execroot = stashed.join("execroot");
        match reuse::reconcile(
            stash,
            &stashed_execroot,
            cas,
            root,
            inputs,
            link_source_directories,
            &live_excluded,
        ) {
            Ok(reconciled) => {
                work = Some(WorkDir(stashed));
                spawn_kept = reconciled.len();
                kept = Some(reconciled);
            }
            Err(_) => {
                reuse::MISSES[reuse::MISS_RECONCILE].fetch_add(1, Ordering::Relaxed);
                let _ = remove_directory(&stashed);
            }
        }
        staging_part(PART_RECONCILE, &mut clock);
    }
    let spawn_reconciled = spawn_clock.elapsed();
    let work = match work {
        Some(work) => work,
        None => {
            let fresh = fresh_work(work_parent, key)?;
            if worker.is_none() {
                ensure_directory(&fresh.0.join("execroot"))?;
            }
            fresh
        }
    };
    let execroot = match (&worker, &local) {
        (Some((lease, _)), _) => lease.execroot().to_path_buf(),
        (None, Some(local)) => local.x.clone(),
        (None, None) => work.0.join("execroot"),
    };
    // New store files are written into the work directory, then linked
    // into `cas/` (CandidateDirectory).
    let _candidates = CandidateDirectory::enter(&work.0, cas);
    // A per-action root's directories, made or found real by staging, stay
    // so until the process starts: its outputs' directories are made
    // without inspecting them again (EnsuredDirectories).
    // Its entries are made and inspected through open directories
    // (root_dirs) until then.
    let ensured = local
        .is_none()
        .then(|| EnsuredDirectories::enter_root(&execroot));
    let staged = if let Some(staging) = local_staging {
        staging
    } else if process && (remote_hit.is_none() || hit_links) && java_strategy.is_none() {
        stage_inputs_kept(
            cas,
            root,
            inputs,
            &execroot,
            kept.as_ref(),
            link_source_directories,
            sandboxed_trees,
            Some(&live_excluded),
        )?
    } else {
        Staging::default()
    };
    drop(kept);
    let spawn_staged = spawn_clock.elapsed();
    // The directories as staging left them, before anything else in the
    // root changes (reuse::record): the next reconciliation trusts the
    // entries of those that did not change.
    let recorded = if reusable {
        let mut clock = std::time::Instant::now();
        let recorded = reuse::record(
            &execroot,
            &staged,
            inputs,
            link_source_directories,
            sandboxed_trees,
        );
        staging_part(PART_RECORD, &mut clock);
        recorded
    } else {
        reuse::Recorded::default()
    };
    if worker.as_ref().is_some_and(|(lease, _)| !lease.sandboxed()) {
        stage_producer_siblings(root, inputs, &execroot)?;
    }
    let spawn_recorded = spawn_clock.elapsed();
    let outputs_since = std::time::Instant::now();
    if let Some(local) = &local {
        local_execroot::prepare_outputs(local, spawn, outputs)?;
    } else {
        for (name, content) in &spawn.extra.param_files {
            write_file(&execroot.join(name), content, 0)?;
        }
        for name in outputs {
            let produced = execroot.join(spawn_path(name));
            if let Some(parent) = produced.parent() {
                ensure_directory(parent)?;
            }
            // Bazel creates tree artifact directories before execution.
            if action.extra.tree_outputs.contains(name) {
                ensure_directory(&produced)?;
            }
        }
    }
    sandbox_prof::add(sandbox_prof::OUTPUTS_PREPARE, outputs_since);
    drop(ensured);
    let started = SystemTime::now();
    let clock = std::time::Instant::now();
    let mut logs = (Vec::new(), Vec::new());
    // Whether the executed spawn ran under the sandbox strategy (N59); a
    // native write, transform or remote hit runs no process at all.
    let mut sandboxed = false;
    // The spawn's runner name (SpawnResult.getRunnerName); none for a write
    // or a native transform.
    let mut runner: Option<&'static str> = None;
    let mut additional_spawns = 0;
    // A Java compilation whose last spawn was a spawn cache hit.
    let mut java_remote_hit = false;
    // Whether the result may be persisted (the action cache, the disk and
    // remote cache): false when a concurrent command rebound a sibling name
    // the spawn was given while it ran (sibling_names). The command still
    // uses the outputs.
    let mut persist = true;
    // A standalone spawn's live input that was not the keyed file
    // (local_execroot::concurrent_change): its result is used, never
    // persisted, like genuine's `--guard_against_concurrent_changes=lite`.
    let mut concurrent: Option<PathBuf> = None;
    // Whether the spawn ran in a sandboxed worker (`--worker_sandboxing`).
    let worker_sandboxed = worker.as_ref().is_some_and(|(lease, _)| lease.sandboxed());
    if let Some(write) = &action.write {
        write_executable_file(
            &execroot.join(&outputs[0]),
            written_content(action, write),
            if write.executable { 0o111 } else { 0 },
        )?;
    } else if let Some(transform) = &action.extra.transform {
        // A native transform reads or links its inputs in place: remote-only
        // ones are materialized first (a runfiles tree links every input);
        // a runfiles manifest records paths only.
        if !matches!(transform, Transform::RunfilesManifest { .. }) {
            for (source, _) in &action.inputs {
                materialize(cas, root, source.as_path())?;
            }
        }
        run_transform(action, transform, &prepared, &execroot, (cas, root))?;
    } else if let Some(hit) = &remote_hit {
        runner = Some(if hit.cached && hit.disk {
            "disk cache hit"
        } else if hit.cached && !remote_exec {
            "remote cache hit"
        } else {
            "remote"
        });
        crate::progress::spawn_started(if hit.cached {
            crate::progress::Strategy::RemoteCache
        } else {
            crate::progress::Strategy::Remote
        });
        // The downloaded (verified) outputs take the place of the process's;
        // they are published below like executed outputs.
        for (name, output) in action.outputs.iter().zip(&hit.outputs) {
            write_downloaded(&execroot.join(spawn_path(name)), output)?;
        }
        replay_logs(action, &hit.stdout, &hit.stderr);
        if crate::exec_log::active() {
            // SpawnResult runner names: RemoteSpawnCache's "remote cache
            // hit", RemoteSpawnRunner's "remote" (a server-side cached
            // result is a cache hit of the remote runner).
            log_spawn(
                spawn,
                spawn_prepared,
                action,
                &execroot,
                if hit.cached && hit.disk {
                    "disk cache hit"
                } else if hit.cached && !remote_exec {
                    "remote cache hit"
                } else {
                    "remote"
                },
                0,
                hit.cached,
                (started, clock.elapsed()),
                remote_spec.as_ref().map(|spec| &spec.key),
            );
        }
    } else if let Some(strategy) = java_strategy {
        let spawn_cache = match java_remote {
            Some(module) => {
                let (remotely, _) = remote_policy(action);
                let cacheable = may_be_cached(action);
                let read = module.read_policy(cacheable, remotely);
                let write = module.write_policy(cacheable, remotely);
                if read.any() || write.any() {
                    let output_paths = match module.output_paths() {
                        Err(crate::remote_cache::CacheError::Capabilities(error)) => {
                            return Err(error);
                        }
                        Err(error) => return Err(error.to_string()),
                        Ok(output_paths) => output_paths,
                    };
                    let platform = crate::remote_execution::platform_properties(
                        &action.remote_platform,
                        &module.default_exec_properties,
                    )
                    .map_err(|error| format!("action '{}': {error}", action.id))?;
                    note_download_store(cache_root);
                    Some(java::SpawnCache {
                        remote: module,
                        read,
                        write,
                        output_paths,
                        platform,
                    })
                } else {
                    None
                }
            }
            None => None,
        };
        let spawn_cache = spawn_cache.filter(|_| action.remote_unsupported.is_none());
        let outcome = java::run(
            action,
            &prepared,
            &work.0,
            &execroot,
            &tmp,
            cas,
            root,
            strategy,
            spawn_cache.as_ref(),
            work_parent,
        );
        match outcome {
            Ok(outcome) => {
                sandboxed = outcome.sandboxed;
                runner = Some(outcome.runner);
                additional_spawns = u8::from(outcome.fallback);
                java_remote_hit = outcome.remote_hit;
                persist &= outcome.persist;
            }
            Err(error) => {
                if strategy == crate::sandbox::Strategy::Sandboxed && crate::sandbox::debug() {
                    let path = work.0.display().to_string();
                    std::mem::forget(work);
                    return Err(format!(
                        "{error}\n\n(sandbox build root retained at '{path}')"
                    ));
                }
                return Err(error);
            }
        }
    } else if let Some((lease, flag_files)) = worker.as_mut() {
        // A persistent worker (crate::worker, WorkerSpawnRunner.exec): the
        // flag files expanded into a WorkRequest, the response's output is
        // the spawn's stderr (`response.getOutputBytes().writeTo(outErr
        // .getErrorStream())`), its exit code the spawn's.
        report_subcommand(spawn, &execroot, "worker");
        crate::progress::spawn_started(crate::progress::Strategy::Worker);
        runner = Some("worker");
        let request_inputs = worker_request_inputs(inputs, &spawn.extra.param_files);
        let read = |path: &str| -> Option<io::Result<Vec<u8>>> {
            declared_input(inputs, &spawn.extra.param_files, Path::new(path))
                .then(|| fs::read(execroot.join(path)))
        };
        check_interrupt(action)?;
        let response = lease.execute(
            flag_files,
            &read,
            request_inputs,
            action.execution_cancel.as_ref(),
        );
        // An interrupted request (the build failed meanwhile) is neither
        // counted nor reported.
        if response
            .as_ref()
            .is_err_and(|error| crate::interrupt::is_interrupted(error))
        {
            return Err(crate::interrupt::interrupted(&action.id));
        }
        crate::sandbox::count(crate::sandbox::Strategy::Worker);
        let response =
            response.map_err(|error| format!("action '{}' failed: {error}", action.id))?;
        check_staged(&staged, &execroot).map_err(|e| format!("action '{}': {e}", action.id))?;
        persist &= staged.names_unchanged(&format!("action '{}'", action.id));
        if crate::exec_log::active() {
            log_spawn(
                spawn,
                spawn_prepared,
                action,
                &execroot,
                "worker",
                response.exit_code,
                false,
                (started, clock.elapsed()),
                remote_spec.as_ref().map(|spec| &spec.key),
            );
        }
        if response.exit_code != 0 {
            // WorkerSpawnRunner: the response's output is the spawn's stderr.
            return Err(crate::action_console::spawn_failure(
                spawn,
                response.exit_code,
                &execroot,
                false,
                crate::action_console::Logs::of(&action.id, b"", response.output.as_bytes()),
            ));
        }
        replay_logs(action, b"", response.output.as_bytes());
        if remote_spec.is_some() {
            logs = (Vec::new(), response.output.into_bytes());
        }
    } else {
        let stdout_path = work.0.join("stdout.log");
        let stderr_path = work.0.join("stderr.log");
        let stdout = create_log(&stdout_path)?;
        let stderr = create_log(&stderr_path)?;
        let argv = arguments(spawn);
        let (strategy, execution_info) = spawn_strategy
            .take()
            .expect("a process spawn resolved its strategy");
        sandboxed = strategy == crate::sandbox::Strategy::Sandboxed;
        runner = Some(strategy.runner_name());
        report_subcommand(spawn, &execroot, strategy.runner_name());
        crate::progress::spawn_started(match strategy {
            crate::sandbox::Strategy::Sandboxed => crate::sandbox::sandboxed_progress(),
            crate::sandbox::Strategy::ProcessWrapper => {
                crate::progress::Strategy::ProcessWrapperSandbox
            }
            _ => crate::progress::Strategy::Local,
        });
        let environment = resolved_environment(action);
        // Every spawn runs under a supervisor that outlives it (Bazel's
        // process-wrapper or linux-sandbox; crate::process_wrapper): a child
        // subreaper that, once the action has exited, kills and reaps every
        // process the action left — also those that left its process group
        // (setsid daemons, double forks) — before the outputs are checked,
        // hashed and published, so no process of the action can change a
        // staged input after `check_staged` or an output after it was hashed
        // (published digests are trusted for the rest of the command and,
        // through the persistent digest memo, by later commands). The action
        // leads its own process group, which the memory watchdog kills on a
        // ceiling hit (crate::memory_limit).
        let mut launch = if sandboxed {
            // The executor starts its own binary (/proc/self/exe) as the
            // sandbox worker (the role linux-sandbox fills as the spawn's
            // argv[0], SandboxedSpawnStrategy.exec ->
            // LinuxSandboxCommandLineBuilder.buildForCommand) with the
            // action's cwd and environment; the worker applies the sandbox
            // and supervises the action. The wrapped argv carries the
            // action's own arguments after --.
            crate::process_wrapper::Launch::sandbox_worker(
                crate::sandbox::wrap(
                    &execroot,
                    &tmp,
                    &environment,
                    &execution_info,
                    &argv,
                    &work.0,
                    None,
                )
                .map_err(|error| format!("action '{}' failed: {error}", action.id))?,
            )
        } else if action.executable_file && !argv[0].starts_with('/') {
            // Bazel runs a File executable by its execution path, relative
            // to the execution root; argv[0] keeps that spelling.
            crate::process_wrapper::Launch::new(
                execroot.join(&argv[0]),
                Some(OsStr::new(&argv[0])),
                &argv[1..],
            )
        } else {
            crate::process_wrapper::Launch::new(&argv[0], None, &argv[1..])
        };
        // LocalSpawnRunner's temporary directory in the execution root,
        // for as long as the spawn runs.
        let _runner_directory = local
            .as_deref()
            .map(crate::execroot::SpawnRunnerDirectory::create);
        let command = launch.command();
        command.current_dir(&execroot).env_clear();
        // Exactly resolved_environment (ActionEnvironment.resolve,
        // ActionEnvironment.java:113-122), the remote key's environment;
        // then PosixLocalEnvProvider's TMPDIR (local_tmpdir), last.
        command.envs(&environment);
        command
            .env("TMPDIR", &tmp)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        // A start that failed did not run the command: retried after
        // descriptor exhaustion (crate::fd_budget) as after ETXTBSY.
        // No spawn starts once the build failed (crate::interrupt).
        check_interrupt(action)?;
        let mut child =
            crate::fd_budget::retry(|| retry_spawn(|| launch.start(), std::thread::sleep))
                .map_err(|e| format!("cannot execute action '{}': {e}", action.id))?;
        // The command holds the only descriptors of the logs: the running
        // spawn costs this process no descriptor for them (like Bazel's
        // server, whose subprocess opens its redirections itself).
        drop(launch);
        // An interrupted spawn (the build failed meanwhile) is neither
        // counted nor reported; its work directory goes with `work`.
        let status = wait_spawn(action, &mut child, strategy)?;
        crate::sandbox::count(strategy);
        let (stdout, stderr) = if remote_spec.is_some() {
            logs = (
                crate::fd_budget::read(&stdout_path)
                    .map_err(|e| format!("cannot read action stdout: {e}"))?,
                crate::fd_budget::read(&stderr_path)
                    .map_err(|e| format!("cannot read action stderr: {e}"))?,
            );
            let stdout = crate::output_filter::oversized(
                "stdout",
                &action.id,
                &stdout_path,
                logs.0.len() as u64,
            )
            .unwrap_or_else(|| logs.0.clone());
            let stderr = crate::output_filter::oversized(
                "stderr",
                &action.id,
                &stderr_path,
                logs.1.len() as u64,
            )
            .unwrap_or_else(|| logs.1.clone());
            (stdout, stderr)
        } else {
            let stdout = reopen_log(&stdout_path)
                .and_then(|mut file| read_log(&mut file, &stdout_path, "stdout", &action.id))
                .map_err(|e| format!("cannot read action stdout: {e}"))?;
            let stderr = reopen_log(&stderr_path)
                .and_then(|mut file| read_log(&mut file, &stderr_path, "stderr", &action.id))
                .map_err(|e| format!("cannot read action stderr: {e}"))?;
            (stdout, stderr)
        };
        // A sandbox setup failure is an infrastructure failure of the
        // strategy (AbstractSandboxSpawnRunner.runSpawn:
        // sandbox.createFileSystem -> "Could not copy inputs into sandbox"),
        // not the action's: the worker reports it through the setup-error
        // file with exit code 126, so a successful spawn never writes it.
        if sandboxed
            && !status.success()
            && let Ok(error) = fs::read_to_string(work.0.join("sandbox-setup-error"))
            && !error.is_empty()
        {
            crate::sandbox::note_setup_failure();
            let message = format!(
                "action '{}' failed: could not set up the sandbox: {}",
                action.id,
                error.trim_end()
            );
            if crate::sandbox::debug() {
                let sandbox_root = work.0.display().to_string();
                std::mem::forget(work);
                return Err(format!(
                    "{message}\n\n(sandbox build root retained at '{sandbox_root}')"
                ));
            }
            return Err(message);
        }
        let check_since = std::time::Instant::now();
        let checked = check_staging(&staged, &execroot);
        let spawn_checked = check_since.elapsed();
        if local.is_none() && staged.files.len() >= spawn_line_minimum() {
            let parts = SPAWN_PARTS.with(|parts| *parts.borrow());
            let mut named = String::new();
            for (index, micros) in parts.iter().enumerate() {
                if *micros > 0 {
                    named.push_str(&format!(
                        " {}={:.3}",
                        STAGING_PART_NAMES[index],
                        *micros as f64 / 1e6
                    ));
                }
            }
            sandbox_prof::spawn_line(format_args!(
                "mnemonic={} id={} files={} reused={} kept={spawn_kept} reconcile={:.3} stage={:.3} record={:.3} ran={:.3} check={:.3} parts:{named}",
                action.extra.mnemonic,
                action.id,
                staged.files.len(),
                spawn_kept > 0,
                spawn_reconciled.as_secs_f64(),
                (spawn_staged - spawn_reconciled).as_secs_f64(),
                (spawn_recorded - spawn_staged).as_secs_f64(),
                clock.elapsed().as_secs_f64() - spawn_checked.as_secs_f64(),
                spawn_checked.as_secs_f64(),
            ));
        }
        checked.map_err(|e| format!("action '{}': {e}", action.id))?;
        persist &= staged.names_unchanged(&format!("action '{}'", action.id));
        if local.is_some() {
            concurrent = local_execroot::concurrent_change(&execroot, &staged);
            persist &= concurrent.is_none();
        }
        if link_source_directories || local.is_some() {
            check_linked_source_directories(inputs, Some(root))
                .map_err(|e| format!("action '{}': {e}", action.id))?;
        }
        if crate::exec_log::active() {
            log_spawn(
                spawn,
                spawn_prepared,
                action,
                &execroot,
                match strategy {
                    crate::sandbox::Strategy::Sandboxed
                    | crate::sandbox::Strategy::ProcessWrapper => strategy.runner_name(),
                    _ => "local",
                },
                status.code().unwrap_or(1),
                false,
                (started, clock.elapsed()),
                remote_spec.as_ref().map(|spec| &spec.key),
            );
        }
        if !status.success() {
            // The sandbox strategies' failure message appends Bazel's
            // suggestion unless --sandbox_debug itself is on (makeFailureMessage,
            // AbstractSandboxSpawnRunner.java:186-195). The sandbox contents —
            // this action's execroot, with the failed action's outputs in it —
            // are retained below exactly when --sandbox_debug is on
            // (runSpawn's finally: sandbox.delete() unless sandboxDebug).
            let sandbox_strategy = matches!(
                strategy,
                crate::sandbox::Strategy::Sandboxed | crate::sandbox::Strategy::ProcessWrapper
            );
            let debug = sandboxed && crate::sandbox::debug();
            let reported = crate::action_console::spawn_failure(
                spawn,
                crate::action_console::raw_exit(status),
                &execroot,
                sandbox_strategy && !crate::sandbox::debug(),
                crate::action_console::Logs::checked(stdout, stderr),
            );
            if debug {
                let sandbox_root = work.0.display().to_string();
                std::mem::forget(work);
                // The native note of where the retained root is (genuine's
                // --sandbox_debug messages name it).
                crate::note!("(sandbox build root retained at '{sandbox_root}')");
            }
            return Err(reported);
        }
        crate::action_console::report_output(
            action,
            crate::action_console::Logs::checked(stdout, stderr),
        );
    }
    let wall = clock.elapsed();
    // JavaHeaderCompileAction.afterExecute of a mapped spawn (executed or a
    // cache hit): its `.jdeps` unmapped in place before publication; the
    // spawn's own (mapped) bytes are what the spawn cache stores.
    let mut spawn_jdeps: Option<(&Path, Vec<u8>)> = None;
    if prepared.mapped
        && action.write.is_none()
        && action.extra.java_compile.is_none()
        && let Some(jdeps) = action
            .extra
            .path_mapping
            .as_deref()
            .and_then(|mapping| mapping.rewrite_jdeps.as_deref())
    {
        let name = Path::new(jdeps);
        if let Some(original) = java::unmap_jdeps(action, name, &execroot.join(spawn_path(name)))? {
            spawn_jdeps = Some((name, original));
        }
    }
    // Publish every output into the completed directory by link or rename,
    // never by copying contents; the manifest describes exactly what is
    // published.
    let symlink_target = match &action.extra.transform {
        Some(Transform::Symlink { target, .. }) => Some(target),
        Some(Transform::RunfilesTree { manifest, .. }) => Some(manifest),
        _ => None,
    };
    let runfiles_sibling = match &action.extra.transform {
        Some(Transform::RunfilesTree { executable, .. }) => Some(executable.as_ref()),
        _ => None,
    };
    let completed = work.0.join("completed");
    ensure_directory(&completed.join("outputs"))?;
    let mut manifest = Manifest {
        format: if persist {
            MANIFEST_FORMAT.into()
        } else {
            transient_manifest_format().to_owned()
        },
        key: key.clone(),
        outputs: Vec::new(),
    };
    // Tree outputs are read (and the blobs of their linked files ensured)
    // before anything is published, while every path their symlinks can
    // name is in place: the inputs, and the other outputs, which publication
    // moves. Every output is normalized first (a regular one here, a tree's
    // entries by their walk), so that a link to another output of the action
    // shows its final mode, as it does once Bazel collected the outputs.
    let mut tree_reads: BTreeMap<&PathBuf, Result<ReadTree, String>> = BTreeMap::new();
    if symlink_target.is_none() && !action.extra.tree_outputs.is_empty() {
        for name in outputs
            .iter()
            .filter(|name| !action.extra.tree_outputs.contains(*name))
        {
            // publish_file checks and normalizes it again.
            let path = execroot.join(spawn_path(name));
            if regular_file(&path, None).is_ok() {
                let _ = set_mode(&path, OUTPUT_MODE);
            }
        }
        let persistent_execroot = (!sandboxed && !worker_sandboxed).then_some(execroot.as_path());
        let walks: Vec<(&PathBuf, Result<WalkedTree, String>)> = outputs
            .iter()
            .filter(|name| action.extra.tree_outputs.contains(*name))
            .map(|name| {
                let pretty = pretty_output(name);
                let output = OutputTree {
                    pretty: &pretty,
                    work: &work.0,
                    execroot: persistent_execroot,
                };
                (
                    name,
                    walk_tree(
                        &execroot.join(spawn_path(name)),
                        Some(root),
                        TreeRead::Output(output),
                    ),
                )
            })
            .collect();
        let reads: Vec<_> = walks
            .into_iter()
            .map(|(name, walked)| (name, walked.and_then(read_walked)))
            .collect();
        for (name, read) in reads {
            let read = read.and_then(|(tree, states)| read_output_tree(cas, root, tree, states));
            tree_reads.insert(name, read);
        }
    }
    // Remote-only outputs (Build without the Bytes): published as metadata.
    let remote_only: BTreeMap<&PathBuf, &crate::reapi::Digest> = match &remote_hit {
        Some(hit) => action
            .outputs
            .iter()
            .zip(&hit.outputs)
            .filter_map(|(name, output)| match output {
                crate::remote_cache::Downloaded::Remote(digest) => Some((name, digest)),
                _ => None,
            })
            .collect(),
        None => BTreeMap::new(),
    };
    let expires = if remote_only.is_empty() {
        0
    } else {
        crate::remote_outputs::expiration()
    };
    let mut registered = Vec::new();
    // The tree outputs as the spawn left them (UploadManifest reads the
    // execution root: a symlink stays one), read before publication
    // normalizes them, for the remote cache upload below.
    let mut tree_uploads: BTreeMap<&PathBuf, Option<crate::remote_cache::DownloadedTree>> =
        BTreeMap::new();
    if remote_hit.is_none()
        && remote_spec.is_some()
        && remote.is_some_and(|_| remote_write(remote_exec, fallback, write).any())
    {
        for name in &action.extra.tree_outputs {
            let tree = tree_upload(&execroot.join(spawn_path(name))).unwrap_or_else(|error| {
                crate::remote_cache::warn(&crate::remote_cache::CacheError::Other(error));
                None
            });
            tree_uploads.insert(name, tree);
        }
    }
    let mut listings = BTreeMap::new();
    // Published tree outputs, for the tree memo once the entry is in place.
    let mut published_trees = Vec::new();
    // Published regular files and their contents, for the digest memos.
    let mut published_files = Vec::new();
    // SkyframeActionExecutor.checkOutputs: every output the action did not
    // create (reportMissingOutputFile) or created invalid — a tree whose
    // walk failed (reportOutputTreeArtifactErrors), an unresolved symlink
    // output that is no symlink, a file output that is a symlink that does
    // not resolve (`is a dangling symbolic link`) — is reported in output
    // order, then the action fails with `not all outputs were created or
    // valid`, on the action-failure console (B112: never native's fatal
    // path, never a publication failure). A file output that is (or
    // resolves to) a directory ends the check there
    // (checkForUnsoundDirectoryOutput returns at the first). Genuine capture
    // tests/fixtures/readonly_tree_outputs (`bad/`).
    let persistent_execroot = (!sandboxed && !worker_sandboxed).then_some(execroot.as_path());
    let mut problems: Vec<crate::action_console::OutputProblem<'_>> = Vec::new();
    for name in outputs
        .iter()
        .filter(|name| !remote_only.contains_key(*name))
    {
        use crate::action_console::OutputProblem;
        let tree = action.extra.tree_outputs.contains(name);
        let symlink = action.extra.symlink_outputs.contains(name);
        // A file output a spawn made (a native transform's are links by
        // design).
        let file = !tree && !symlink && symlink_target.is_none();
        let path = execroot.join(spawn_path(name));
        let unsound = || {
            OutputProblem::Invalid(format!(
                "output '{}' of {} is a directory but was not declared as such",
                pretty_output(name),
                crate::action_console::target_label(action)
            ))
        };
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                problems.push(OutputProblem::Missing { path: name, tree });
            }
            Ok(metadata) if symlink && !metadata.file_type().is_symlink() => {
                problems.push(OutputProblem::Invalid(format!(
                    "declared output '{}' is not a symlink",
                    pretty_output(name)
                )));
            }
            Ok(metadata) if file && metadata.is_dir() => {
                problems.push(unsound());
                break;
            }
            Ok(metadata) if file && metadata.file_type().is_symlink() => {
                // Genuine reads the output through the link once the
                // spawn's sandbox and temporary directory are gone
                // (ActionOutputMetadataStore: any failure to stat it is
                // reportMissingOutputFile's dangling link).
                let into_work = fs::read_link(&path).is_ok_and(|target| {
                    target.is_absolute()
                        && target.starts_with(&work.0)
                        && !persistent_execroot.is_some_and(|execroot| target.starts_with(execroot))
                });
                match fs::metadata(&path) {
                    Ok(resolved) if !into_work && resolved.is_dir() => {
                        problems.push(unsound());
                        break;
                    }
                    // A link to a regular file: genuine's output is the
                    // file it resolves to (its metadata read through the
                    // link); natively the link becomes a copy of that file,
                    // before anything is published (a link to another
                    // output still resolves), then is published like any
                    // output — as a tree's links are (docs/TREE_SYMLINKS.md).
                    Ok(resolved) if !into_work && resolved.is_file() => {
                        if let Err(error) = materialize_output_link(&path) {
                            problems.push(OutputProblem::Invalid(error));
                        }
                    }
                    Ok(_) if !into_work => problems.push(OutputProblem::Invalid(
                        regular_file(&path, None).err().unwrap_or_else(|| {
                            format!("symlink is not allowed: '{}'", path.display())
                        }),
                    )),
                    _ => problems.push(OutputProblem::Invalid(format!(
                        "{}'{}' is a dangling symbolic link",
                        if action.extra.mnemonic == "Genrule" {
                            "declared output "
                        } else {
                            "output "
                        },
                        pretty_output(name)
                    ))),
                }
            }
            // A FIFO, a socket, a device: no regular file.
            Ok(metadata) if file && !metadata.is_file() => {
                problems.push(OutputProblem::Invalid(
                    regular_file(&path, None)
                        .err()
                        .unwrap_or_else(|| format!("expected regular file: '{}'", path.display())),
                ));
            }
            _ => {
                if let Some(Err(error)) = tree_reads.get(name) {
                    problems.push(OutputProblem::Invalid(error.clone()));
                }
            }
        }
    }
    if !problems.is_empty() {
        return Err(crate::action_console::missing_outputs(
            action, &problems, runner,
        ));
    }
    for name in outputs {
        let source = execroot.join(spawn_path(name));
        let target = completed.join("outputs").join(name);
        let tree_output = action.extra.tree_outputs.contains(name);
        let mut publish = || -> Result<Output, String> {
            let hex_name = hex(name.as_os_str().as_bytes());
            if let Some(digest) = remote_only.get(name) {
                registered.push((name.clone(), (*digest).clone()));
                return Ok(Output {
                    name: hex_name,
                    digest: digest.hash.clone(),
                    mode: OUTPUT_MODE,
                    tree: None,
                    symlink: None,
                    runfiles: None,
                    remote: Some(RemoteRecord {
                        size: digest.size,
                        expires,
                    }),
                });
            }
            // An unresolved symlink output: the symlink itself, published
            // as is; its value is its link text
            // (ActionOutputMetadataStore.fileArtifactValueFromArtifact ->
            // FileArtifactValue.createForUnresolvedSymlink), and anything
            // else at its path fails like SkyframeActionExecutor
            // .checkOutputs (NotASymlinkException).
            if action.extra.symlink_outputs.contains(name) {
                let metadata = fs::symlink_metadata(&source)
                    .map_err(|e| io_error("cannot inspect", &source, e))?;
                if !metadata.file_type().is_symlink() {
                    return Err(format!(
                        "declared output '{}' is not a symlink",
                        pretty_output(name)
                    ));
                }
                let link =
                    fs::read_link(&source).map_err(|e| io_error("cannot read link", &source, e))?;
                if let Some(parent) = target.parent() {
                    ensure_directory(parent)?;
                }
                rename_output(&source, &target)
                    .map_err(|e| io_error("cannot publish", &target, e))?;
                let text = link.as_os_str().as_bytes();
                return Ok(Output {
                    name: hex_name,
                    digest: unresolved_symlink_digest(text).hex(),
                    mode: metadata.permissions().mode() & 0o7777,
                    tree: None,
                    symlink: Some(hex(text)),
                    runfiles: None,
                    remote: None,
                });
            }
            if let Some(symlink_target) = symlink_target {
                let metadata = fs::symlink_metadata(&source)
                    .map_err(|e| io_error("cannot inspect", &source, e))?;
                if !metadata.file_type().is_symlink() {
                    return Err(format!("expected symlink: '{}'", source.display()));
                }
                let link =
                    fs::read_link(&source).map_err(|e| io_error("cannot read link", &source, e))?;
                if let Some(parent) = target.parent() {
                    ensure_directory(parent)?;
                }
                rename_output(&source, &target)
                    .map_err(|e| io_error("cannot publish", &target, e))?;
                let symlink = Some(hex(link.as_os_str().as_bytes()));
                let runfiles = match runfiles_sibling {
                    Some(sibling) => Some(publish_runfiles_tree(
                        &execroot,
                        &completed.join("outputs"),
                        name,
                        sibling.map(|sibling| match &inputs[sibling] {
                            Staged::File(input) => (sibling, input),
                            Staged::Tree(_) | Staged::SourceDirectory(_) | Staged::Symlink(_) => {
                                unreachable!("checked by run_transform")
                            }
                        }),
                    )?),
                    None => None,
                };
                return Ok(match &inputs[symlink_target] {
                    Staged::File(input) => Output {
                        name: hex_name,
                        digest: input.digest.hex(),
                        mode: input.mode,
                        tree: None,
                        symlink,
                        runfiles,
                        remote: None,
                    },
                    Staged::Tree(tree) => {
                        listings.insert(name.clone(), tree_listing(tree));
                        Output {
                            name: hex_name,
                            digest: String::new(),
                            mode: TREE_ROOT_MODE,
                            tree: Some(tree_manifest(tree)),
                            symlink,
                            runfiles: None,
                            remote: None,
                        }
                    }
                    Staged::SourceDirectory(_) | Staged::Symlink(_) => {
                        unreachable!("checked by run_transform")
                    }
                });
            }
            if tree_output {
                let read = tree_reads
                    .remove(name)
                    .expect("every tree output was read")?;
                let tree = publish_tree(cas, root, &source, &target, read)?;
                listings.insert(name.clone(), tree_listing(&tree));
                let output = Output {
                    name: hex_name,
                    digest: String::new(),
                    mode: TREE_ROOT_MODE,
                    tree: Some(tree_manifest(&tree)),
                    symlink: None,
                    runfiles: None,
                    remote: None,
                };
                published_trees.push((name, tree));
                return Ok(output);
            }
            // Match metadata collection order: a successful action may leave a
            // regular output unreadable. Normalize before reading its bytes,
            // but never chmod a symlink or a path through a linked ancestor.
            let input = publish_file(cas, root, &source, &target)?;
            let digest = input.digest;
            published_files.push((name, input));
            Ok(Output {
                name: hex_name,
                digest: digest.hex(),
                mode: OUTPUT_MODE,
                tree: None,
                symlink: None,
                runfiles: None,
                remote: None,
            })
        };
        // What checkOutputs rejects was reported above: what is left is a
        // failure to publish (B112), reported like a failed action.
        let output = publish().map_err(|e| {
            crate::action_console::unpublished_outputs(
                action,
                &e,
                runner.is_some_and(|runner| runner.ends_with("-sandbox")),
            )
        })?;
        manifest.outputs.push(output);
    }
    let manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|e| format!("cannot encode manifest: {e}"))?;
    write_file(&completed.join("manifest.json"), &manifest_bytes, 0)?;
    // Same-filesystem rename publishes all declared files and the manifest at
    // once. Crash durability is not promised; damaged entries rebuild on use.
    fs::rename(&completed, &cached).map_err(|e| io_error("cannot publish action", &cached, e))?;
    if let Some(local) = &local {
        local_execroot::relink_published(local, &cached, action);
    }
    for (name, digest) in registered {
        crate::remote_outputs::register(
            cached.join("outputs").join(&name),
            name,
            crate::remote_outputs::RemoteFile {
                hash: digest.hash,
                size: digest.size,
            },
        );
    }
    // What a consumer would read from the published entry: the same files,
    // digests and (normalized) modes at their published paths.
    for (name, input) in &published_files {
        remember_published(cas, &cached, &cached.join("outputs").join(name), input);
    }
    for (name, tree) in published_trees {
        let path = cached.join("outputs").join(name);
        if published_output(Some(root), &path) {
            let tree = relocated(tree, &path);
            for input in tree.files.values() {
                remember_published(cas, &cached, &input.path, input);
            }
            remember_tree(path, Arc::new(tree));
        }
    }
    if let Some(hit) = &remote_hit {
        // A remotely executed spawn counts as executed; the remote executor
        // stored its result.
        let mut done = result(listings, false, hit.cached);
        done.remote_executed = !hit.cached;
        done.runner = runner;
        return Ok(done);
    }
    if let (Some(remote), Some(spec)) = (remote, &remote_spec)
        && persist
        && remote_write(remote_exec, fallback, write).any()
    {
        let uploads = action
            .outputs
            .iter()
            .map(|name| {
                let path = cached.join("outputs").join(name);
                let output = if action.extra.symlink_outputs.contains(name) {
                    symlink_upload(&path)?
                } else if let Some((_, original)) =
                    spawn_jdeps.as_ref().filter(|(jdeps, _)| jdeps == name)
                {
                    Some(crate::remote_cache::Output::File(original.clone()))
                } else if let Some(tree) = tree_uploads.remove(name) {
                    tree.map(crate::remote_cache::Output::Directory)
                } else {
                    Some(crate::remote_cache::Output::File(
                        crate::fd_budget::read(&path)
                            .map_err(|e| io_error("cannot read output", &path, e))?,
                    ))
                };
                // The spawn's output path (the mapped one of a mapped spawn,
                // RemotePathResolver.createMapped).
                Ok(output
                    .map(|output| (crate::remote_cache::path_string(&spawn_path(name)), output)))
            })
            .collect::<Result<Option<Vec<_>>, String>>()?;
        // RemoteExecutionService.reportUploadError: every upload failure,
        // credential helper failures included, is a warning.
        match uploads {
            Some(uploads) => {
                let uploads = uploads
                    .into_iter()
                    .map(|(name, output)| Ok((name?, output)))
                    .collect::<Result<Vec<_>, String>>()?;
                if let Err(error) = remote.upload(
                    spec,
                    &uploads,
                    &logs.0,
                    &logs.1,
                    started,
                    wall,
                    remote_write(remote_exec, fallback, write),
                ) {
                    crate::remote_cache::warn(&error);
                }
            }
            None => crate::remote_cache::warn(&crate::remote_cache::CacheError::Other(format!(
                "not uploaded for {}: an absolute symlink output to a directory or a special file in a tree artifact",
                action.id
            ))),
        }
    } else if let (Some(_), Some(_), Some(changed)) = (remote, &remote_spec, &concurrent)
        && remote_write(remote_exec, fallback, write).any()
    {
        // RemoteExecutionService.uploadOutputs (:1772-1785): a local
        // result whose main-repository source changed while it ran is not
        // uploaded (`--guard_against_concurrent_changes=lite`, the default).
        crate::note!(
            "WARNING: {}: Skipping uploading outputs because of concurrent modifications with --guard_against_concurrent_changes enabled: {} was modified during execution",
            crate::action_console::target_label(action),
            execroot.join(changed).display()
        );
    }
    // --sandbox_debug retains the sandbox build root after the build too
    // (SandboxOptions.sandbox_debug: "the sandbox root contents are left
    // untouched after a build").
    if sandboxed && crate::sandbox::debug() {
        std::mem::forget(work);
    } else if reusable {
        let path = work.release();
        if !reuse::put(
            cache_root,
            &action.extra.mnemonic,
            &action.id,
            &path,
            &staged,
            recorded,
        ) {
            let mut clock = std::time::Instant::now();
            let _ = trash::delete_work(&path);
            staging_part(PART_REMOVE, &mut clock);
        }
    }
    let mut done = result(listings, false, java_remote_hit);
    done.runner = runner;
    done.additional_spawns = additional_spawns;
    Ok(done)
}

mod java;
mod local_execroot;
mod reuse;
mod root_dirs;
mod sandbox_prof;
mod sibling_names;
mod trash;
mod tree_stamps;

pub use local_execroot::{
    PublishedPlacement, placement as local_placement, reset as reset_local_execroot,
};

pub use reuse::StashScope;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::{Arc, Barrier};

    include!("../tests/support/executable_script.rs");

    /// A test action's `stat` command line for the host's stat(1): GNU
    /// `stat -c` as written on Linux, BSD `stat -f` (`%Lp` for `%a`) on
    /// macOS.
    fn stat_command(command: &str) -> String {
        if cfg!(target_os = "linux") {
            command.to_owned()
        } else {
            command
                .replace("stat -c", "stat -f")
                .replace("stat -L -c", "stat -L -f")
                .replace("%a", "%Lp")
        }
    }

    /// sweep_work: a work directory whose owner file is not locked goes,
    /// even while another process has the pid (reused); one without an
    /// owner file (an older binary's) only once no process has the pid; this
    /// process's own and other names are never touched.
    #[test]
    fn work_directories_of_gone_owners_are_swept() {
        let fixture = Fixture::new();
        let work = fixture.0.join("work");
        fs::create_dir(&work).unwrap();
        let key = "a".repeat(64);
        let root = |pid: u32| {
            let path = work.join(format!("{key}-{pid}-0"));
            fs::create_dir_all(path.join("execroot/ro")).unwrap();
            fs::set_permissions(path.join("execroot/ro"), fs::Permissions::from_mode(0o555))
                .unwrap();
            path
        };
        let mut reused = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut older = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        // The pid of a dead owner, now another process's (not holding the
        // owner file's lock).
        let dead_owner = root(reused.id());
        fs::write(work_owner_file(&work, reused.id()), b"").unwrap();
        // A tree it moved to the trash (trash) goes with them.
        let dead_trash = work.join(format!("trash-{}-7", reused.id()));
        fs::create_dir_all(dead_trash.join("sub")).unwrap();
        // An older binary's, its pid running.
        let unclaimed = root(older.id());
        let own = root(std::process::id());
        let other = work.join("bazel-workers-1");
        fs::create_dir(&other).unwrap();
        sweep_work(&work);
        assert!(!dead_owner.exists());
        assert!(!dead_trash.exists());
        assert!(!work_owner_file(&work, reused.id()).exists());
        assert!(unclaimed.exists() && own.exists() && other.exists());
        older.kill().unwrap();
        older.wait().unwrap();
        reused.kill().unwrap();
        reused.wait().unwrap();
        sweep_work(&work);
        assert!(!unclaimed.exists());
        assert!(own.exists() && other.exists());
        remove_directory(&own).unwrap();
    }

    /// A repository tree republished while an action ran (replaced as a
    /// whole: another directory at the path) is checked by path after the
    /// process, not through the directory staging opened: a changed file
    /// there is a modified input.
    // Linux only: fd-relative lstat staging needs O_PATH.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_republished_tree_directory_is_checked_by_path() {
        let fixture = Fixture::new();
        let tree = fixture.0.join("tree");
        fs::create_dir(&tree).unwrap();
        let file = tree.join("f.h");
        fs::write(&file, b"keyed\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let staged = {
            let _scope = EnsuredDirectories::enter();
            let (metadata, directory) = tree_file_metadata(&file).unwrap();
            assert!(directory.is_some());
            vec![StagedFile {
                destination: PathBuf::from("external/r/f.h"),
                blob: file.clone(),
                state: inode_state(&metadata),
                tree_link: Some(digest(b"keyed\n")),
                ctime: (metadata.ctime(), metadata.ctime_nsec()),
                tree_directory: directory,
                live: false,
            }]
        };
        let execroot = fixture.0.join("execroot");
        fs::create_dir(&execroot).unwrap();
        // Unchanged: through the open directory.
        assert!(check_staged(&staged, &execroot).is_ok());
        // Republished with other bytes: the old directory keeps the keyed
        // file, the path names the new one.
        fs::rename(&tree, fixture.0.join("old")).unwrap();
        fs::create_dir(&tree).unwrap();
        fs::write(&file, b"other\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let error = check_staged(&staged, &execroot).unwrap_err();
        assert!(error.contains("external/r/f.h was modified"), "{error}");
        // Republished with the keyed bytes: unchanged.
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"keyed\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(check_staged(&staged, &execroot).is_ok());
    }

    /// A tree file verified before (verified_tree_files) is staged in that
    /// state without being inspected; the check after the process compares
    /// its change time too, so a rewrite in place that kept the size and
    /// restored the modification time fails the action and drops the
    /// entry (the next staging inspects the file and fails), while a mere
    /// change of the change time with the keyed content (a tool
    /// hardlinked the file) passes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_verified_tree_file_changed_in_place_fails_the_check() {
        let fixture = Fixture::new();
        let file = fixture.0.join("tree/f.h");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"keyed\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let metadata = fs::symlink_metadata(&file).unwrap();
        let input = Input {
            path: file.clone(),
            digest: digest(b"keyed\n"),
            size: 6,
            executable: 0,
            mode: 0o444,
        };
        let verified = VerifiedTreeFile {
            state: inode_state(&metadata),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
            digest: input.digest,
        };
        let execroot = fixture.0.join("execroot");
        fs::create_dir(&execroot).unwrap();
        let stage = |name: &str| {
            let _scope = EnsuredDirectories::enter();
            let mut staged = Vec::new();
            stage_tree_link(&input, &execroot, Path::new(name), &mut staged, None).map(|()| staged)
        };
        remember_tree_file(&file, verified);
        let staged = stage("a").unwrap();
        assert!(check_staged(&staged, &execroot).is_ok());
        // A hardlink elsewhere: another change time, the keyed bytes.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::hard_link(&file, fixture.0.join("link")).unwrap();
        assert!(check_staged(&staged, &execroot).is_ok());
        assert!(verified_tree_file(&file).is_none());
        // Verified again, then rewritten in place: same size, the
        // modification time restored.
        let metadata = fs::symlink_metadata(&file).unwrap();
        remember_tree_file(
            &file,
            VerifiedTreeFile {
                state: inode_state(&metadata),
                ctime: (metadata.ctime(), metadata.ctime_nsec()),
                digest: input.digest,
            },
        );
        let staged = stage("b").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&file, b"forged").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::File::open(&file)
            .unwrap()
            .set_modified(metadata.modified().unwrap())
            .unwrap();
        let error = check_staged(&staged, &execroot).unwrap_err();
        assert!(error.contains("b was modified"), "{error}");
        assert!(verified_tree_file(&file).is_none());
        let error = stage("c").err().unwrap();
        assert!(
            error.contains("changed while it was being staged"),
            "{error}"
        );
    }

    /// Execution-root reuse (reuse, docs/HARDLINK_STAGING.md): actions of
    /// one mnemonic run one after another in one reused root, and each sees
    /// exactly its own inputs — not the previous action's inputs, outputs,
    /// parameter files or what its process left (a file, a directory, an
    /// input's link replaced by another file) — with the same inodes.
    /// (Execution-root reuse needs the umask from /proc: Linux only.)
    #[cfg(target_os = "linux")]
    #[test]
    fn reused_execution_roots_hold_exactly_each_actions_inputs() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let source = |name: &str, content: &str| -> SharedPath {
            let path = fixture.0.join(name);
            fs::write(&path, content).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            path.into()
        };
        let (a, b) = (source("a", "alpha\n"), source("b", "beta\n"));
        let action = |id: &str, inputs: Vec<(SharedPath, &str)>, command: &str| Action {
            id: id.into(),
            command: command.into(),
            inputs: inputs
                .into_iter()
                .map(|(path, name)| (path, PathBuf::from(name).into()))
                .collect(),
            outputs: vec![PathBuf::from(format!("out/{id}"))],
            shell_strict: true,
            execution_info: BTreeSet::from(["no-sandbox".to_owned()]),
            extra: ActionExtra {
                mnemonic: "Reuse".into(),
                ..ActionExtra::default()
            },
            ..Default::default()
        };
        let reused = reuse::COUNTS[0].load(Ordering::Relaxed);
        let _scope = StashScope::enter(&cache);
        // The first leaves junk beside and below its inputs, replaces one
        // input's link by a file of its own, and records the inode of `a`.
        let first = execute(
            &cache,
            &action(
                "first",
                vec![(a.clone(), "src/a"), (b.clone(), "src/b")],
                "stat -c %i src/a > out/first; touch src/junk; mkdir -p src/dir out/extra; \
                 touch src/dir/x; rm -f src/b; echo forged > src/b",
            ),
        )
        .unwrap();
        // The second has `b` only (`a` and the junk are gone, `b` is the
        // source's content again), the third both (`a` is the same inode).
        let second = execute(
            &cache,
            &action(
                "second",
                vec![(b.clone(), "src/b")],
                "test ! -e src/a && test ! -e src/junk && test ! -e src/dir && \
                 test ! -e out/first && test ! -e out/extra && cat src/b > out/second",
            ),
        )
        .unwrap();
        let third = execute(
            &cache,
            &action(
                "third",
                vec![(a.clone(), "src/a"), (b.clone(), "src/b")],
                "ls -A src > out/third; stat -c %i src/a >> out/third; cat src/a src/b >> out/third",
            ),
        )
        .unwrap();
        let first_inode = fs::read_to_string(&first.outputs[0]).unwrap();
        assert_eq!(fs::read_to_string(&second.outputs[0]).unwrap(), "beta\n");
        assert_eq!(
            fs::read_to_string(&third.outputs[0]).unwrap(),
            format!("a\nb\n{first_inode}alpha\nbeta\n")
        );
        assert!(reuse::COUNTS[0].load(Ordering::Relaxed) >= reused + 2);
        drop(_scope);
        // The scope's end removes the stashed roots.
        let work = work_directories(&cache.join("work"));
        assert!(work.is_empty(), "{work:?}");
    }

    /// While a scheduler runs on a cache (its StashScope), a reused root's
    /// subtree that no input needs is moved out of the root before the
    /// spawn starts and removed in the background with the work directories
    /// of ended actions (trash, genuine's asynchronous tree deleter); the
    /// scope's end removes what is left and waits, so nothing stays in
    /// `work/`. (Execution-root reuse needs the umask from /proc: Linux
    /// only.)
    #[cfg(target_os = "linux")]
    #[test]
    fn unneeded_subtrees_and_ended_roots_are_removed_in_the_background() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let source = |name: &str| -> SharedPath {
            let path = fixture.0.join(name);
            fs::write(&path, name).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            path.into()
        };
        let (a, b) = (source("a"), source("b"));
        let action = |id: &str, inputs: Vec<(SharedPath, &str)>, command: &str| Action {
            id: id.into(),
            command: command.into(),
            inputs: inputs
                .into_iter()
                .map(|(path, name)| (path, PathBuf::from(name).into()))
                .collect(),
            outputs: vec![PathBuf::from(format!("out/{id}"))],
            shell_strict: true,
            execution_info: BTreeSet::from(["no-sandbox".to_owned()]),
            extra: ActionExtra {
                mnemonic: "Trash".into(),
                ..ActionExtra::default()
            },
            ..Default::default()
        };
        let moved = trash::COUNTS[0].load(Ordering::Relaxed);
        let scope = StashScope::enter(&cache);
        execute(
            &cache,
            &action(
                "first",
                vec![(a.clone(), "one/deep/a"), (b.clone(), "two/b")],
                "mkdir -p one/deep/made && touch one/deep/made/x; cat one/deep/a > out/first",
            ),
        )
        .unwrap();
        // The second takes the first's root: `one/` (with what the process
        // made in it) is not needed and goes; the spawn never sees it.
        let second = execute(
            &cache,
            &action(
                "second",
                vec![(b.clone(), "two/b")],
                "test ! -e one && ls -A > out/second; cat two/b >> out/second",
            ),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&second.outputs[0]).unwrap(),
            "out\ntwo\nb"
        );
        assert!(trash::COUNTS[0].load(Ordering::Relaxed) > moved);
        drop(scope);
        let work = work_directories(&cache.join("work"));
        assert!(work.is_empty(), "{work:?}");
    }

    /// The error of a staging on helpers is the one a sequential staging
    /// reports, the first failing input's in the inputs' order (review of
    /// P12): two inputs whose files are not the keyed ones, far apart, and
    /// whichever helper meets one first, the earlier one is reported, run
    /// after run.
    #[test]
    fn a_staging_on_helpers_reports_the_first_failing_input() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let cas = cache.join(CAS);
        fs::create_dir_all(&cas).unwrap();
        let mut inputs = BTreeMap::new();
        // Ten units of whole directories (STAGING_UNIT), the failures in
        // the first and the last.
        let (early, late) = (9, 600);
        for i in 0..640 {
            let path = fixture.0.join(format!("s{i:03}"));
            let content = format!("input {i}\n");
            fs::write(&path, &content).unwrap();
            // Two inputs keyed with other bytes than their files hold.
            let keyed = if i == early || i == late {
                format!("other {i}\n")
            } else {
                content.clone()
            };
            inputs.insert(
                PathBuf::from(format!("d{:02}/f{i:03}", i / 8)),
                Staged::File(Input {
                    path,
                    digest: digest(keyed.as_bytes()),
                    size: content.len() as u64,
                    executable: 0,
                    mode: 0o644,
                }),
            );
        }
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(Some(8)));
        let before = PARALLEL_STAGINGS.load(Ordering::Relaxed);
        for run in 0..20 {
            let execroot = fixture.0.join(format!("execroot-{run}"));
            fs::create_dir(&execroot).unwrap();
            let error = match stage_inputs(&cas, &cache, &inputs, &execroot, None) {
                Ok(_) => panic!("run {run}: staged"),
                Err(error) => error,
            };
            assert!(
                error.contains(&format!("s{early:03}")) && !error.contains(&format!("s{late:03}")),
                "run {run}: {error}"
            );
        }
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(None));
        if available_cores() > 1 {
            assert!(PARALLEL_STAGINGS.load(Ordering::Relaxed) > before);
        }
    }

    /// A directory chain thousands of levels deep (a spawn can leave one)
    /// is removed without recursion (review of P12: one stack frame per
    /// level overflowed a thread's stack), with two descriptors at most.
    #[test]
    fn a_chain_thousands_of_directories_deep_is_removed() {
        use rustix::fs::{Mode, OFlags, mkdirat, openat};
        let fixture = Fixture::new();
        let top = fixture.0.join("deep");
        fs::create_dir(&top).unwrap();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut current = openat(rustix::fs::CWD, &top, flags, Mode::empty()).unwrap();
        for level in 0..5000 {
            if level % 1000 == 0 {
                // A file now and then.
                drop(
                    openat(
                        &current,
                        "file",
                        OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC,
                        Mode::from_raw_mode(0o444),
                    )
                    .unwrap(),
                );
            }
            mkdirat(&current, "d", Mode::from_raw_mode(0o755)).unwrap();
            let child = openat(&current, "d", flags, Mode::empty()).unwrap();
            if level % 1000 == 500 {
                // A read-only level (a sealed tree) now and then.
                rustix::fs::fchmod(&current, Mode::from_raw_mode(0o555)).unwrap();
            }
            current = child;
        }
        drop(current);
        // On a thread with a small stack, as the background remover's.
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || remove_directory(&top).unwrap())
            .unwrap()
            .join()
            .unwrap();
        assert!(!fixture.0.join("deep").exists());
    }

    /// A directory moved out of the tree being removed, mid-walk, under the
    /// same name (review of P12): the walk notices that `..` is no longer
    /// the directory it came down from and stops with an error, removing
    /// nothing outside the tree — not the moved directory, not the
    /// directories beside it that share names with what was still to
    /// remove.
    #[test]
    fn a_directory_moved_out_mid_removal_stops_the_removal_outside_it() {
        let fixture = Fixture::new();
        let start = fixture.0.join("start");
        let outside = fixture.0.join("outside");
        let names: Vec<String> = (0..8).map(|i| format!("sub{i}")).collect();
        for name in &names {
            fs::create_dir_all(start.join("a").join(name)).unwrap();
            fs::write(start.join("a").join(name).join("file"), b"inside").unwrap();
            // A decoy outside with the same name, and something in it.
            fs::create_dir_all(outside.join(name)).unwrap();
            fs::write(outside.join(name).join("decoy"), b"outside").unwrap();
        }
        // When the first of `a`'s subdirectories has been emptied, it is
        // moved beside the decoys (its own decoy making way).
        let moved: std::rc::Rc<std::cell::RefCell<Option<String>>> = Default::default();
        let seen = std::rc::Rc::clone(&moved);
        let (from, to) = (start.join("a"), outside.clone());
        REMOVAL_EMPTIED_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |depth, name| {
                let mut seen = seen.borrow_mut();
                if depth == 2 && seen.is_none() {
                    let name = name.to_string_lossy().into_owned();
                    fs::remove_dir_all(to.join(&name)).unwrap();
                    fs::rename(from.join(&name), to.join(&name)).unwrap();
                    *seen = Some(name);
                }
            }))
        });
        let removed = remove_directory(&start);
        REMOVAL_EMPTIED_HOOK.with(|hook| *hook.borrow_mut() = None);
        let moved = moved.borrow().clone().expect("the hook moved a directory");
        // The moved directory (emptied before the move) is left alone, and
        // every decoy keeps its file.
        assert!(outside.join(&moved).is_dir());
        for name in names.iter().filter(|name| **name != moved) {
            assert_eq!(
                fs::read(outside.join(name).join("decoy")).unwrap(),
                b"outside",
                "{name}"
            );
        }
        let error = removed.unwrap_err().to_string();
        assert!(
            error.contains("was moved while it was being removed"),
            "{error}"
        );
    }

    /// A candidate in the work directory that cannot be linked into `cas/`
    /// (two mounts of one filesystem: EXDEV, which the device check misses)
    /// is made again in `cas/`, and later candidates go there (review of
    /// P12).
    #[test]
    fn a_candidate_that_cannot_be_linked_into_the_store_is_made_there() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let cas = cache.join(CAS);
        let work = cache.join("work").join("w");
        fs::create_dir_all(&cas).unwrap();
        fs::create_dir_all(&work).unwrap();
        let source = fixture.0.join("source");
        fs::write(&source, b"across\n").unwrap();
        let input = Input {
            path: source,
            digest: digest(b"across\n"),
            size: 7,
            executable: 0,
            mode: 0o644,
        };
        let _candidates = CandidateDirectory::enter(&work, &cas);
        assert!(candidate_path(&cas, "x").starts_with(&work));
        FORCE_CANDIDATE_EXDEV.with(|hook| hook.set(true));
        let blob = ensure_blob(&cas, &input, &cache);
        FORCE_CANDIDATE_EXDEV.with(|hook| hook.set(false));
        let across = CANDIDATES_ACROSS_MOUNTS.swap(false, Ordering::Relaxed);
        let blob = blob.unwrap();
        assert!(across);
        assert_eq!(fs::read(&blob).unwrap(), b"across\n");
        assert!(blob_valid(&blob, &input).unwrap());
        // No candidate is left in either directory.
        assert!(fs::read_dir(&work).unwrap().next().is_none());
        let names: Vec<_> = fs::read_dir(&cas)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [blob.file_name().unwrap().to_owned()]);
    }

    /// A staging root's open `cas/` removed meanwhile and made again (a
    /// removed cache), with a valid blob already there: the candidate is
    /// linked by path, finds the blob and leaves it alone (review of P12:
    /// the stale descriptor's ENOENT fell through to a rename over the blob,
    /// another inode under every link of the old one).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stale_store_directory_links_candidates_by_path() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let cas = cache.join(CAS);
        let work = cache.join("work").join("w");
        let execroot = work.join("execroot");
        fs::create_dir_all(&cas).unwrap();
        fs::create_dir_all(&execroot).unwrap();
        let _root = root_dirs::enter(&execroot);
        let _candidates = CandidateDirectory::enter(&work, &cas);
        let candidate = candidate_path(&cas, "stale");
        assert!(candidate.starts_with(&work));
        fs::write(&candidate, b"stale\n").unwrap();
        let blob = cas.join("blob");
        // The store's descriptor is opened, then the store removed and made
        // again, and the blob made there meanwhile.
        assert!(root_dirs::store_of(&blob).is_some());
        fs::remove_dir(&cas).unwrap();
        fs::create_dir(&cas).unwrap();
        fs::write(&blob, b"stale\n").unwrap();
        let inode = ino(&blob);
        assert_eq!(
            store_candidate(&candidate, &blob, || Ok(true)).unwrap(),
            Some(false)
        );
        assert_eq!(ino(&blob), inode);
        assert!(!candidate.exists());
    }

    /// Reused roots trust the directories found as staging recorded them
    /// (reuse::record): their recorded listings stand for reading them and
    /// kept entries are not inspected one by one, yet each action still
    /// sees exactly its inputs — also after a process replaced an input,
    /// left a file beside one or removed one (its directory changed).
    #[cfg(target_os = "linux")]
    #[test]
    fn reused_roots_trust_only_unchanged_directories() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let source = |name: &str, content: &str| -> SharedPath {
            let path = fixture.0.join(name);
            fs::write(&path, content).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            path.into()
        };
        let (a, b, c) = (
            source("a", "alpha\n"),
            source("b", "beta\n"),
            source("c", "gamma\n"),
        );
        let action = |id: &str, command: &str| Action {
            id: id.into(),
            command: command.into(),
            inputs: vec![
                (a.clone(), PathBuf::from("src/x/a").into()),
                (b.clone(), PathBuf::from("src/y/b").into()),
                (c.clone(), PathBuf::from("src/c").into()),
            ]
            .into(),
            outputs: vec![PathBuf::from(format!("out/{id}"))],
            shell_strict: true,
            execution_info: BTreeSet::from(["no-sandbox".to_owned()]),
            extra: ActionExtra {
                mnemonic: "Trust".into(),
                ..ActionExtra::default()
            },
            ..Default::default()
        };
        let listed = reuse::LISTED.load(Ordering::Relaxed);
        let _scope = StashScope::enter(&cache);
        // The first command outlasts the racy margin (reuse::record), so
        // the change times its staging left are settled at the next record.
        let check = "cat src/x/a src/y/b src/c > out/";
        let first = execute(
            &cache,
            &action("first", &format!("sleep 2.2; {check}first")),
        )
        .unwrap();
        let second = execute(
            &cache,
            &action(
                "second",
                &format!(
                    "{check}second; ls -A src src/x src/y >> out/second; \
                     rm -f src/y/b; echo forged > src/y/b; touch src/x/junk"
                ),
            ),
        )
        .unwrap();
        // `src/y/b` replaced and `src/x/junk` left: those directories are
        // read again, the forged file and the junk go; `src` is trusted
        // (staging the second root changed nothing in it, so its change
        // time is the first staging's, older than the second's record).
        let third = execute(
            &cache,
            &action(
                "third",
                &format!("{check}third; ls -A src src/x src/y >> out/third"),
            ),
        )
        .unwrap();
        assert!(reuse::LISTED.load(Ordering::Relaxed) > listed);
        let expected = "alpha\nbeta\ngamma\n";
        assert_eq!(fs::read_to_string(&first.outputs[0]).unwrap(), expected);
        let listing = "src:\nc\nx\ny\n\nsrc/x:\na\n\nsrc/y:\nb\n";
        assert_eq!(
            fs::read_to_string(&second.outputs[0]).unwrap(),
            format!("{expected}{listing}")
        );
        assert_eq!(
            fs::read_to_string(&third.outputs[0]).unwrap(),
            format!("{expected}{listing}")
        );
        drop(_scope);
    }

    /// The work directories in `work` (not the owner files, claim_work).
    fn work_directories(work: &Path) -> Vec<PathBuf> {
        fs::read_dir(work)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with(".owner-"))
            .map(|entry| entry.path())
            .collect()
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = crate::test_temp::root();
            loop {
                let path = root.join(format!(
                    "native-action-test-{}-{}",
                    std::process::id(),
                    NEXT_WORK.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(fs::canonicalize(path).unwrap()),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("{e}"),
                }
            }
        }

        fn cache(&self) -> PathBuf {
            self.0.join("cache")
        }

        fn action(&self) -> Action {
            let source = self.0.join("source");
            fs::write(&source, b"hello\n").unwrap();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
            Action {
                id: "copy".into(),
                command: "cat src/input > out/result".into(),
                inputs: vec![(source.into(), PathBuf::from("src/input").into())].into(),
                outputs: vec![PathBuf::from("out/result")],
                write: None,
                program: None,
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                shell_strict: true,
                extra: ActionExtra::default(),
                ..Default::default()
            }
        }

        fn assert_unpublished(&self) {
            let path = self.cache().join("actions");
            if path.exists() {
                assert_eq!(fs::read_dir(path).unwrap().count(), 0);
            }
            let path = self.cache().join("work");
            if path.exists() {
                assert_eq!(work_directories(&path), Vec::<PathBuf>::new());
            }
        }

        fn write_action(&self, content: Vec<u8>) -> Action {
            Action {
                id: "write".into(),
                command: String::new(),
                inputs: Vec::new().into(),
                outputs: vec!["out/result".into()],
                write: Some(WriteAction {
                    content: content.into(),
                    executable: false,
                }),
                program: None,
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                shell_strict: true,
                extra: ActionExtra::default(),
                ..Default::default()
            }
        }

        fn direct_action(&self, script: &str) -> Action {
            let source = self.0.join("executable-source");
            // Not fs::write: see write_executable_script (ETXTBSY).
            write_executable_script(&source, script, 0o755);
            Action {
                id: "direct".into(),
                command: String::new(),
                inputs: vec![(source.into(), "tools/quoted '$ tool".into())].into(),
                outputs: vec!["out/result".into()],
                write: None,
                program: Some("./tools/quoted '$ tool".into()),
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                shell_strict: true,
                extra: ActionExtra::default(),
                ..Default::default()
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Published tree artifacts are read-only (0555) directories.
            let _ = remove_directory(&self.0);
        }
    }

    #[test]
    fn runfiles_tree_publishes_links_and_validates_cached_entries() {
        let fixture = Fixture::new();
        let data = fixture.0.join("data.txt");
        fs::write(&data, b"data\n").unwrap();
        let manifest = fixture.0.join("b.runfiles_manifest");
        fs::write(&manifest, b"_main/d data\n").unwrap();
        let exe = fixture.0.join("b");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let action = Action {
            id: "tree".into(),
            command: String::new(),
            inputs: vec![
                (data.clone().into(), "pkg/data.txt".into()),
                (
                    manifest.clone().into(),
                    "bin/pkg/b.runfiles_manifest".into(),
                ),
                (exe.clone().into(), "bin/pkg/b".into()),
            ]
            .into(),
            outputs: vec!["bin/pkg/b.runfiles/MANIFEST".into()],
            write: None,
            program: None,
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            shell_strict: false,
            extra: ActionExtra {
                transform: Some(Transform::RunfilesTree {
                    entries: vec![
                        ("_main/pkg/d".into(), Some("pkg/data.txt".into())),
                        ("_main/pkg/__init__.py".into(), None),
                    ]
                    .into(),
                    manifest: "bin/pkg/b.runfiles_manifest".into(),
                    executable: Some("bin/pkg/b".into()),
                    create: true,
                }),
                ..ActionExtra::default()
            },
            ..Action::default()
        };
        let first = execute(&fixture.cache(), &action).unwrap();
        assert!(!first.cache_hit);
        let manifest_link = &first.outputs[0];
        assert_eq!(fs::read_link(manifest_link).unwrap(), manifest);
        let tree = manifest_link.parent().unwrap();
        assert_eq!(fs::read_link(tree.join("_main/pkg/d")).unwrap(), data);
        assert_eq!(
            fs::metadata(tree.join("_main/pkg/__init__.py"))
                .unwrap()
                .len(),
            0
        );
        // The sibling is the executable's store blob (one inode), not a link.
        let sibling = tree.parent().unwrap().join("b");
        let metadata = fs::symlink_metadata(&sibling).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o555);
        let blob = fixture
            .cache()
            .join("cas")
            .join(format!("{}-555", digest(b"#!/bin/sh\n")));
        assert_eq!(metadata.ino(), fs::metadata(&blob).unwrap().ino());
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // A damaged sibling or tree entry is rebuilt.
        fs::remove_file(&sibling).unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        fs::write(tree.join("_main/extra"), b"").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        // Content changes of a linked source do not change the tree.
        fs::write(&data, b"changed\n").unwrap();
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // Settled, the tree's directories are stamped
        // (crate::action::tree_stamps): a later check lists nothing, and an
        // entry added to any of them still rebuilds the tree.
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(true));
        let entry = tree.ancestors().nth(4).unwrap().to_path_buf();
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert!(entry.join(tree_stamps::FILE_NAME).exists());
        let stamped = tree_stamps::COUNTS[0].load(Ordering::Relaxed);
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert!(tree_stamps::COUNTS[0].load(Ordering::Relaxed) > stamped);
        // The change falls after the stamped times, as settled ones are.
        wait_past_directory_times(&fixture.0, tree);
        fs::write(tree.join("_main/pkg/extra"), b"").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert!(!tree.join("_main/pkg/extra").exists());
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(false));
        // SKIP mode: only MANIFEST and `_main`.
        let mut skip = action.clone();
        if let Some(Transform::RunfilesTree { create, .. }) = &mut skip.extra.transform {
            *create = false;
        }
        let skipped = execute(&fixture.cache(), &skip).unwrap();
        let tree = skipped.outputs[0].parent().unwrap();
        let mut names: Vec<_> = fs::read_dir(tree)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["MANIFEST", "_main"]);
    }

    #[test]
    fn native_write_large_binary_and_shell_text_are_not_executed() {
        let fixture = Fixture::new();
        let marker = fixture.0.join("subprocess-ran");
        let mut content = format!(
            "#!/bin/bash\ntouch '{}'\n$(touch '{}')\n",
            marker.display(),
            marker.display()
        )
        .into_bytes();
        content.extend((0..300 * 1024).map(|i| (i % 256) as u8));
        let action = fixture.write_action(content.clone());
        let first = execute(&fixture.cache(), &action).unwrap();
        assert!(!first.cache_hit);
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), content);
        assert_eq!(
            fs::metadata(&first.outputs[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert!(!marker.exists());
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(work_directories(&fixture.cache().join("work")).len(), 0);
    }

    #[test]
    fn namespace_overlap_prefilter_finds_every_equal_or_containing_pair() {
        let candidates = [
            "", "a", "a/b", "a/b-x", "a/b/c", "a//b/c", "a/./b", "a/b/", "b", "/abs", "/abs/x",
            "a/../b", "a/..",
        ];
        // Every small namespace (inputs, outputs, parameter files) over the
        // candidates against the pairwise definition.
        for mask in 0u32..(1 << 9) {
            let pick = |offset: usize| -> Vec<PathBuf> {
                (0..3)
                    .filter(|bit| mask & (1 << (offset + bit)) != 0)
                    .map(|bit| {
                        PathBuf::from(candidates[(offset * 3 + bit * 5 + mask as usize) % 13])
                    })
                    .collect()
            };
            let inputs = pick(0);
            let outputs = pick(3);
            let params = pick(6);
            let mut action = Action {
                inputs: inputs
                    .iter()
                    .map(|p| (PathBuf::from("src").into(), p.into()))
                    .collect(),
                outputs: outputs.clone(),
                ..Action::default()
            };
            action.extra.param_files = params.iter().map(|p| (p.clone(), Vec::new())).collect();
            // The precondition (validate_structure checks every path first).
            if !inputs
                .iter()
                .chain(&outputs)
                .chain(&params)
                .all(|path| validate_relative(path).is_ok())
            {
                continue;
            }
            let mut distinct: Vec<&Path> = Vec::new();
            for input in &inputs {
                if !distinct.contains(&input.as_path()) {
                    distinct.push(input);
                }
            }
            distinct.extend(outputs.iter().chain(&params).map(PathBuf::as_path));
            let expected = distinct.iter().enumerate().any(|(i, a)| {
                distinct
                    .iter()
                    .enumerate()
                    .any(|(j, b)| i != j && (a.starts_with(b) || b.starts_with(a)))
            });
            assert_eq!(
                namespace_may_overlap(&action),
                expected,
                "{inputs:?} {outputs:?} {params:?}"
            );
        }
    }

    #[test]
    fn native_write_content_mode_and_variant_are_keyed() {
        let fixture = Fixture::new();
        let mut action = fixture.write_action(b"original\0".to_vec());
        let first = execute(&fixture.cache(), &action).unwrap();
        action.write.as_mut().unwrap().executable = true;
        let executable = execute(&fixture.cache(), &action).unwrap();
        assert!(!executable.cache_hit);
        assert_ne!(first.outputs, executable.outputs);
        assert_eq!(
            fs::metadata(&executable.outputs[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        {
            let write = action.write.as_mut().unwrap();
            let mut bytes = write.content.to_vec();
            bytes.push(0xff);
            write.content = bytes.into();
        }
        let changed = execute(&fixture.cache(), &action).unwrap();
        assert!(!changed.cache_hit);
        assert_ne!(executable.outputs, changed.outputs);
        assert_eq!(fs::read(&changed.outputs[0]).unwrap(), b"original\0\xff");
        let mut empty = fixture.write_action(Vec::new());
        let write_key = prepare(&empty, None).unwrap().key;
        empty.write = None;
        assert_ne!(write_key, prepare(&empty, None).unwrap().key);
    }

    #[test]
    fn native_write_tampered_bytes_and_mode_rebuild() {
        let fixture = Fixture::new();
        let action = fixture.write_action(b"restored\0".to_vec());
        let first = execute(&fixture.cache(), &action).unwrap();
        let path = &first.outputs[0];
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(path, b"tampered").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(fs::read(path).unwrap(), b"restored\0");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn invalid_write_shapes_rejected_before_cache_io() {
        let fixture = Fixture::new();
        let original = fixture.write_action(vec![0]);
        for case in 0..6 {
            let mut action = original.clone();
            match case {
                0 => action.command = "true".into(),
                1 => action.arguments.push(Default::default()),
                2 => {
                    action.environment.insert("KEY".into(), "value".into());
                }
                3 => action
                    .inputs
                    .push((fixture.0.join("missing").into(), "input".into())),
                4 => action.outputs.clear(),
                5 => action.outputs.push("other".into()),
                _ => unreachable!(),
            }
            assert!(
                validate_structure(&action)
                    .unwrap_err()
                    .contains("write action")
            );
            assert!(
                execute(&fixture.cache(), &action)
                    .unwrap_err()
                    .contains("write action")
            );
            assert!(!fixture.cache().exists());
        }
    }

    #[test]
    fn direct_executable_input_preserves_literal_arguments_and_environment() {
        let fixture = Fixture::new();
        let mut action = fixture.direct_action(
            "#!/bin/bash\nfalse\nfalse | true\ntest \"$#\" = 4 || exit 12\ncase \"$(export -p)\" in *' PATH='*) exit 13;; esac\ntest -z \"${HOME+x}\" || exit 14\n[[ $TMPDIR = /* ]] && test -d \"$TMPDIR\" || exit 15\nprintf '%s\\0' \"$0\" \"$1\" \"$2\" \"$3\" \"$4\" \"$VALUE\" > out/result\n",
        );
        let marker = fixture.0.join("expanded");
        action.arguments = vec![
            String::new().into(),
            "雪 'quotes'".into(),
            "$HOME *".into(),
            format!("$(touch '{}')", marker.display()).into(),
        ];
        action
            .environment
            .insert("VALUE".into(), "$literal 雪".into());
        let first = execute(&fixture.cache(), &action).unwrap();
        let expected: Vec<u8> = std::iter::once(action.program.as_deref().unwrap())
            .chain(action.arguments.iter().map(|argument| argument.as_str()))
            .chain(std::iter::once(action.environment["VALUE"].as_str()))
            .flat_map(|value| value.bytes().chain(std::iter::once(0)))
            .collect();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), expected);
        assert!(!marker.exists());
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.shell_strict = false;
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.arguments.swap(0, 1);
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.environment.insert("VALUE".into(), "changed".into());
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn direct_program_content_mode_path_and_variant_are_keyed() {
        let fixture = Fixture::new();
        let mut action = fixture.direct_action("#!/bin/sh\nprintf first > out/result\n");
        let first = execute(&fixture.cache(), &action).unwrap();
        fs::set_permissions(&action.inputs[0].0, fs::Permissions::from_mode(0o744)).unwrap();
        let mode = execute(&fixture.cache(), &action).unwrap();
        assert!(!mode.cache_hit);
        assert_ne!(first.outputs, mode.outputs);
        fs::write(
            &action.inputs[0].0,
            "#!/bin/sh\nprintf changed > out/result\n",
        )
        .unwrap();
        let content = execute(&fixture.cache(), &action).unwrap();
        assert!(!content.cache_hit);
        assert_eq!(fs::read(&content.outputs[0]).unwrap(), b"changed");
        action.program = Some("tools/quoted '$ tool".into());
        let path = execute(&fixture.cache(), &action).unwrap();
        assert!(!path.cache_hit);
        assert_ne!(content.outputs, path.outputs);
        let direct_key = prepare(&action, None).unwrap().key;
        action.program = None;
        assert_ne!(direct_key, prepare(&action, None).unwrap().key);
    }

    #[test]
    fn direct_program_searches_explicit_path_and_accepts_absolute_paths() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command.clear();
        action.arguments = vec!["src/input".into(), "out/result".into()];
        action.program = Some("cp".into());
        action.environment.insert("PATH".into(), "/bin".into());
        let searched = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&searched.outputs[0]).unwrap(), b"hello\n");
        action.program = Some("/bin/cp".into());
        let absolute = execute(&fixture.cache(), &action).unwrap();
        assert!(!absolute.cache_hit);
        assert_eq!(fs::read(&absolute.outputs[0]).unwrap(), b"hello\n");
        action.program = Some("cp".into());
        action
            .environment
            .insert("PATH".into(), "/no/such/directory".into());
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("cannot execute action")
        );
    }

    #[test]
    fn direct_failed_process_has_bounded_logs_and_no_publication() {
        let fixture = Fixture::new();
        let action = fixture.direct_action(
            "#!/bin/sh\nprintf partial > out/result\nhead -c 100000 /dev/zero\nprintf stdout-end\nhead -c 100000 /dev/zero >&2\nprintf stderr-end >&2\nexit 7\n",
        );
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(error.contains("failed: (Exit 7): "));
        // The whole output, as the console shows it (bounded by
        // --experimental_ui_max_stdouterr_bytes, crate::output_filter).
        assert!(error.contains("stdout-end") && error.contains("stderr-end"));
        assert!(error.contains("partial") || error.contains("stdout-end"));
        assert_eq!(error.matches("[truncated:").count(), 0);
        assert!(
            error.len() > 200_000 && error.len() < 200_000 + 1024,
            "{}",
            error.len()
        );
        fixture.assert_unpublished();
        fs::write(
            &action.inputs[0].0,
            "#!/bin/sh\nprintf recovered > out/result\n",
        )
        .unwrap();
        let recovered = execute(&fixture.cache(), &action).unwrap();
        fs::set_permissions(&recovered.outputs[0], fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&recovered.outputs[0], "tampered").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(fs::read(&recovered.outputs[0]).unwrap(), b"recovered");
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn invalid_direct_shapes_are_rejected_before_cache_io() {
        let fixture = Fixture::new();
        let original = fixture.direct_action("#!/bin/sh\nexit 0\n");
        fs::remove_file(&original.inputs[0].0).unwrap();
        for case in 0..6 {
            let mut action = original.clone();
            match case {
                0 => action.program = Some(String::new()),
                1 => action.program = Some("bad\0program".into()),
                2 => action.command = "true".into(),
                3 => action.arguments.push("bad\0argument".into()),
                4 => {
                    action.environment.insert("bad=key".into(), "value".into());
                }
                5 => {
                    action.inputs.clear();
                    action.write = Some(WriteAction {
                        content: Vec::new().into(),
                        executable: false,
                    });
                }
                _ => unreachable!(),
            }
            let structural = validate_structure(&action).unwrap_err();
            assert_eq!(execute(&fixture.cache(), &action).unwrap_err(), structural);
            assert!(!fixture.cache().exists());
        }
    }

    #[test]
    fn shell_strictness_controls_errexit_and_pipeline_status() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        for command in [
            "false; printf ok > out/result",
            "false | printf ok > out/result",
        ] {
            action.command = command.into();
            action.shell_strict = false;
            let lax = execute(&fixture.cache(), &action).unwrap();
            assert!(!lax.cache_hit);
            assert_eq!(fs::read(&lax.outputs[0]).unwrap(), b"ok");
            action.shell_strict = true;
            assert!(
                execute(&fixture.cache(), &action)
                    .unwrap_err()
                    .contains("failed: (Exit 1): ")
            );
        }
        action.shell_strict = false;
        action.command = "printf partial > out/result; true | false".into();
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("failed: (Exit 1): ")
        );
    }

    #[test]
    fn padded_shell_has_empty_zero_and_literal_first_argument() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.shell_strict = false;
        // Without padding `$0` is the shell, as in Bazel's `bash -c CMD` (N41).
        action.command =
            "test \"$0\" = /bin/bash && test \"$#\" = 0 && printf ok > out/result".into();
        execute(&fixture.cache(), &action).unwrap();
        action.shell_pad = true;
        action.command = "test \"$0\" = '' && test \"$#\" = 0 && printf ok > out/result".into();
        execute(&fixture.cache(), &action).unwrap();
        action.arguments = vec!["雪 $HOME 'literal'".into()];
        action.command =
            "test \"$0\" = '' && test \"$#\" = 1 && printf '%s' \"$1\" > out/result".into();
        let result = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::read(&result.outputs[0]).unwrap(),
            action.arguments[0].as_bytes()
        );
    }

    #[test]
    fn shell_strictness_is_keyed_only_for_shell_actions() {
        let fixture = Fixture::new();
        let mut shell = fixture.action();
        let strict = execute(&fixture.cache(), &shell).unwrap();
        shell.shell_strict = false;
        let lax = execute(&fixture.cache(), &shell).unwrap();
        assert!(!lax.cache_hit);
        assert_ne!(strict.outputs, lax.outputs);
        let mut write = fixture.write_action(b"native".to_vec());
        let first = execute(&fixture.cache(), &write).unwrap();
        write.shell_strict = false;
        let second = execute(&fixture.cache(), &write).unwrap();
        assert!(second.cache_hit);
        assert_eq!(first.outputs, second.outputs);
    }

    #[test]
    fn shell_arguments_are_literal_ordered_and_keyed() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.shell_pad = true;
        let marker = fixture.0.join("argument-ran");
        action.arguments = vec![
            String::new().into(),
            "雪 🦀".into(),
            "$HOME 'quoted' \\\n".into(),
            format!("$(touch '{}')", marker.display()).into(),
        ];
        action.command = "test \"$0\" = '' && test \"$#\" = 4 && printf '%s\\0' \"$1\" \"$2\" \"$3\" \"$4\" > out/result".into();
        let expected: Vec<u8> = action
            .arguments
            .iter()
            .flat_map(|arg| arg.bytes().chain(std::iter::once(0)))
            .collect();
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), expected);
        assert!(!marker.exists());
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.arguments.swap(0, 1);
        let reordered = execute(&fixture.cache(), &action).unwrap();
        assert!(!reordered.cache_hit);
        assert_ne!(first.outputs, reordered.outputs);
        action.arguments.clear();
        action.command = "test \"$0\" = '' && test \"$#\" = 0 && printf ok > out/result".into();
        execute(&fixture.cache(), &action).unwrap();
    }

    #[test]
    fn shell_environment_is_exact_keyed_and_tmpdir_is_the_local_one() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.environment = BTreeMap::from([
            ("VALUE".into(), "literal $HOME 雪".into()),
            ("PATH".into(), "/explicit/path".into()),
            ("LANG".into(), "POSIX".into()),
            ("LC_ALL".into(), "POSIX".into()),
            ("TMPDIR".into(), "/explicit/tmp".into()),
            ("EMPTY".into(), String::new()),
        ]);
        // PosixLocalEnvProvider.rewriteLocalEnv (:41-59): an action TMPDIR
        // never reaches the process; the client's TMPDIR (or /tmp) does.
        action.command = format!(
            "test \"$PATH\" = /explicit/path && test \"$LANG\" = POSIX && test \"$LC_ALL\" = POSIX && test \"$TMPDIR\" = '{}' && test -d \"$TMPDIR\" && test \"${{EMPTY+x}}\" = x && test -z \"$EMPTY\" && test -z \"${{HOME+x}}\" && printf '%s' \"$VALUE\" > out/result",
            local_tmpdir().display()
        );
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::read(&first.outputs[0]).unwrap(),
            "literal $HOME 雪".as_bytes()
        );
        let reordered: BTreeMap<_, _> = action
            .environment
            .iter()
            .rev()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        action.environment = reordered;
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.environment.insert("VALUE".into(), "changed".into());
        let changed = execute(&fixture.cache(), &action).unwrap();
        assert!(!changed.cache_hit);
        assert_ne!(first.outputs, changed.outputs);
        assert_eq!(fs::read(&changed.outputs[0]).unwrap(), b"changed");
        action
            .environment
            .insert("UNUSED".into(), "also-keyed".into());
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn invalid_shell_arguments_and_environment_rejected_before_cache_io() {
        let fixture = Fixture::new();
        let original = fixture.action();
        for (name, value) in [
            ("", "value"),
            ("a=b", "value"),
            ("a\0b", "value"),
            ("key", "a\0b"),
        ] {
            let mut action = original.clone();
            action.environment.insert(name.into(), value.into());
            assert!(
                execute(&fixture.cache(), &action)
                    .unwrap_err()
                    .contains("environment")
            );
            assert!(!fixture.cache().exists());
        }
        let mut action = original;
        action.arguments.push("a\0b".into());
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("argument contains a NUL")
        );
        assert!(!fixture.cache().exists());
    }

    #[test]
    fn successful_hit_and_output_order() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command += "; printf second > other; chmod 751 out/result";
        action.outputs.push("other".into());
        let first = execute(&fixture.cache(), &action).unwrap();
        assert!(!first.cache_hit);
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), b"hello\n");
        assert_eq!(fs::read(&first.outputs[1]).unwrap(), b"second");
        assert_eq!(
            fs::metadata(&first.outputs[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        let second = execute(&fixture.cache(), &action).unwrap();
        assert!(second.cache_hit);
        assert_eq!(first.outputs, second.outputs);
        action.outputs.reverse();
        let reordered = execute(&fixture.cache(), &action).unwrap();
        assert!(reordered.cache_hit);
        assert_eq!(reordered.outputs[0], first.outputs[1]);
    }

    #[test]
    fn content_command_id_and_mode_invalidation() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let first = execute(&fixture.cache(), &action).unwrap();
        fs::write(&action.inputs[0].0, b"changed").unwrap();
        let changed = execute(&fixture.cache(), &action).unwrap();
        assert!(!changed.cache_hit);
        assert_ne!(first.outputs, changed.outputs);
        assert_eq!(fs::read(&changed.outputs[0]).unwrap(), b"changed");
        action.command += "; printf ! >> out/result";
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        fs::set_permissions(&action.inputs[0].0, fs::Permissions::from_mode(0o755)).unwrap();
        action.command += "; test -x src/input";
        let executable = execute(&fixture.cache(), &action).unwrap();
        assert!(!executable.cache_hit);
        // Change only mode, not command or contents.
        fs::set_permissions(&action.inputs[0].0, fs::Permissions::from_mode(0o744)).unwrap();
        let mode_changed = execute(&fixture.cache(), &action).unwrap();
        assert!(!mode_changed.cache_hit);
        assert_ne!(executable.outputs, mode_changed.outputs);
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // SURVEY3 S1: the id (the owner) is not keyed, the mnemonic is
        // (SpawnAction.computeKey).
        action.id += "-new";
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.extra.mnemonic = "Other".into();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn tampered_missing_mode_and_manifest_rebuild() {
        let fixture = Fixture::new();
        let action = fixture.action();
        let result = execute(&fixture.cache(), &action).unwrap();
        let path = &result.outputs[0];
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(path, "tampered").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(fs::read(path).unwrap(), b"hello\n");
        for mode in [0o444, 0o644, 0o755, 0o4755] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                OUTPUT_MODE
            );
        }
        fs::remove_file(path).unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        let entry = path.parent().unwrap().parent().unwrap().parent().unwrap();
        fs::write(entry.join("manifest.json"), b"{}").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        fs::remove_file(path).unwrap();
        symlink(&action.inputs[0].0, path).unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert!(!fs::symlink_metadata(path).unwrap().file_type().is_symlink());
    }

    /// An entry an earlier binary wrote with a `native-action-v8` manifest
    /// is never trusted, even when it is self-consistent — the shape of an
    /// entry whose output was another action's (the stale-digest bug,
    /// docs/DIGEST_MEMO.md "Upgrade note"): the action runs again without an
    /// error, the entry is replaced by one of this format with the action's
    /// own bytes, and that one is a cache hit.
    #[test]
    fn entries_of_earlier_manifest_formats_are_executed_again() {
        let fixture = Fixture::new();
        let action = fixture.action();
        let first = execute(&fixture.cache(), &action).unwrap();
        let path = &first.outputs[0];
        let entry = path.parent().unwrap().parent().unwrap().parent().unwrap();
        let manifest_path = entry.join("manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["format"], MANIFEST_FORMAT);
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // As the bug left it: another action's bytes, named by the manifest.
        let other = b"other action's bytes\n";
        fs::remove_file(path).unwrap();
        write_file(path, other, 0).unwrap();
        set_mode(path, OUTPUT_MODE).unwrap();
        manifest["format"] = "native-action-v8".into();
        manifest["outputs"][0]["digest"] = digest(other).hex().into();
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        // Accepted as it stands, it would be a hit with the wrong bytes.
        let mut current = manifest.clone();
        current["format"] = MANIFEST_FORMAT.into();
        fs::write(&manifest_path, serde_json::to_vec(&current).unwrap()).unwrap();
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(fs::read(path).unwrap(), other);
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let again = execute(&fixture.cache(), &action).unwrap();
        assert!(!again.cache_hit);
        assert_eq!(again.outputs, first.outputs);
        assert_eq!(fs::read(path).unwrap(), b"hello\n");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(rewritten["format"], MANIFEST_FORMAT);
        assert_eq!(rewritten["outputs"][0]["digest"], digest(b"hello\n").hex());
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn failures_do_not_publish_and_can_retry() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command =
            "echo stdout-message; echo stderr-message >&2; echo partial > out/result; exit 7"
                .into();
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(
            error.contains("stdout-message")
                && error.contains("stderr-message")
                && error.contains('7')
        );
        fixture.assert_unpublished();
        action.command = "true".into();
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("not all outputs were created or valid")
        );
        fixture.assert_unpublished();
        // The same key retries cleanly when an external prerequisite changes.
        let prerequisite = fixture.0.join("ready");
        action.command = format!(
            "test -f '{}' && cat src/input > out/result",
            prerequisite.display()
        );
        assert!(execute(&fixture.cache(), &action).is_err());
        fixture.assert_unpublished();
        fs::write(prerequisite, b"").unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn shell_failures_and_pipeline_failures_do_not_publish() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let marker = fixture.0.join("continued");
        for command in ["false; echo ok > out/result", "false | cat > out/result"] {
            action.command = format!("{command}; touch '{}'", marker.display());
            let error = execute(&fixture.cache(), &action).unwrap_err();
            assert!(error.contains("failed: (Exit 1): "), "{error}");
            assert!(!marker.exists());
            fixture.assert_unpublished();
        }
    }

    #[test]
    fn substantial_logs_succeed_or_fail_with_bounded_tails() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let logs = "printf stdout-start; head -c 1048576 /dev/zero | tr '\\0' x; printf stdout-end; printf stderr-start >&2; head -c 1048576 /dev/zero | tr '\\0' y >&2; printf stderr-end >&2";
        action.command = format!("{logs}; printf artifact > out/result");
        let result = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&result.outputs[0]).unwrap(), b"artifact");
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(work_directories(&fixture.cache().join("work")).len(), 0);

        let failed_fixture = Fixture::new();
        action.command = format!("{logs}; printf partial > out/result; false");
        let error = execute(&failed_fixture.cache(), &action).unwrap_err();
        // As the console shows it: each stream past
        // --experimental_ui_max_stdouterr_bytes (1 MiB) replaced by the
        // notice, unread (crate::output_filter::oversized).
        assert_eq!(
            error
                .matches("exceeds maximum size of --experimental_ui_max_stdouterr_bytes=1048576 bytes; skipping")
                .count(),
            2,
            "{error}"
        );
        assert!(error.len() < 4096);
        assert!(!error.contains("stdout-end") && !error.contains("stderr-start"));
        failed_fixture.assert_unpublished();
    }

    #[test]
    fn log_tails_are_bounded_and_mark_only_truncation() {
        let fixture = Fixture::new();
        let path = fixture.0.join("log");
        for length in [0, 10, LOG_TAIL_BYTES, LOG_TAIL_BYTES + 1] {
            fs::write(&path, vec![b'x'; length]).unwrap();
            let tail = log_tail(&mut File::open(&path).unwrap()).unwrap();
            assert_eq!(tail.contains("[truncated:"), length > LOG_TAIL_BYTES);
            assert_eq!(tail.matches('x').count(), length.min(LOG_TAIL_BYTES));
            assert!(tail.len() <= LOG_TAIL_BYTES + 100);
        }
        fs::write(&path, vec![0xff; LOG_TAIL_BYTES + 1]).unwrap();
        let tail = log_tail(&mut File::open(&path).unwrap()).unwrap();
        assert!(tail.starts_with("[truncated:"));
        assert!(tail.len() <= 3 * LOG_TAIL_BYTES + 100);
    }

    #[test]
    fn structure_validation_does_not_require_sources_or_create_cache() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        fs::remove_file(&action.inputs[0].0).unwrap();
        validate_structure(&action).unwrap();
        action
            .inputs
            .push((fixture.0.join("also-missing").into(), "src/input".into()));
        validate_structure(&action).unwrap();
        action.outputs.clear();
        validate_structure(&action).unwrap();

        action.command = "true\0; echo unreachable".into();
        assert!(validate_structure(&action).unwrap_err().contains("NUL"));
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("NUL")
        );
        assert!(!fixture.cache().exists());
    }

    #[test]
    fn unsafe_paths_rejected_before_shell() {
        let fixture = Fixture::new();
        let original = fixture.action();
        fs::remove_file(&original.inputs[0].0).unwrap();
        let marker = fixture.0.join("ran");
        for name in [
            "",
            "/absolute",
            "../escape",
            "a/../b",
            "./a",
            "a/./b",
            "a//b",
            "a/",
            "a\0b",
        ] {
            for input in [false, true] {
                let mut action = original.clone();
                action.command = format!("touch '{}'", marker.display());
                if input {
                    action.inputs[0].1 = name.into();
                } else {
                    action.outputs[0] = name.into();
                }
                assert!(validate_structure(&action).is_err(), "accepted {name:?}");
                assert!(
                    execute(&fixture.cache(), &action).is_err(),
                    "accepted {name:?}"
                );
                assert!(!marker.exists());
            }
        }
        for name in ["src", "src/input", "src/input/child"] {
            let mut action = original.clone();
            action.outputs = vec![name.into()];
            assert!(validate_structure(&action).is_err());
            assert!(execute(&fixture.cache(), &action).is_err());
        }
        let mut action = original.clone();
        action.outputs = vec!["a".into(), "a/b".into()];
        assert!(validate_structure(&action).is_err());
        assert!(execute(&fixture.cache(), &action).is_err());
        action.outputs = vec!["a".into(), "a".into()];
        assert!(validate_structure(&action).is_err());
        action = original.clone();
        let first = action.inputs[0].0.clone();
        action.inputs.push((first, "src".into()));
        assert!(validate_structure(&action).is_err());
        assert!(execute(&fixture.cache(), &action).is_err());
        assert!(!fixture.cache().exists());
        fixture.assert_unpublished();
    }

    #[test]
    fn equal_input_lists_share_one_list_and_a_change_copies_it() {
        let list = |tag: &str| -> InputPairs {
            (0..10)
                .map(|index| {
                    let path = SharedPath::from(format!("src/{tag}{index}").as_str());
                    (path.clone(), path)
                })
                .collect::<Vec<_>>()
                .into()
        };
        let first = list("share-test-a").shared();
        let second = list("share-test-a").shared();
        assert!(first.shares(&second));
        assert_eq!(first, second);
        assert!(!first.shares(&list("share-test-b").shared()));
        // Too short to be looked up.
        let short = || -> InputPairs { first[..2].to_vec().into() };
        assert!(!short().shared().shares(&short().shared()));
        // A change copies the shared list first.
        let mut changed = second.clone();
        changed.push(first[0].clone());
        assert!(!changed.shares(&first));
        assert_eq!(first.len(), 10);
        assert_eq!(changed.len(), 11);
        // Weak entries: a list nobody holds is not handed out.
        drop((first, second, changed));
        let again = list("share-test-a").shared();
        assert_eq!(again.len(), 10);
    }

    #[test]
    fn duplicate_mappings_and_input_order() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let source = action.inputs[0].0.clone();
        action.inputs.push((source, "second".into()));
        let first = execute(&fixture.cache(), &action).unwrap();
        action.inputs.reverse();
        let again = action.inputs[0].clone();
        action.inputs.push(again);
        let second = execute(&fixture.cache(), &action).unwrap();
        assert!(second.cache_hit);
        assert_eq!(first.outputs, second.outputs);
        let identical = fixture.0.join("identical");
        fs::write(&identical, b"hello\n").unwrap();
        fs::set_permissions(&identical, fs::Permissions::from_mode(0o644)).unwrap();
        action.inputs.push((identical.into(), "src/input".into()));
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        let conflicting = fixture.0.join("different");
        fs::write(&conflicting, "different").unwrap();
        action.inputs.push((conflicting.into(), "src/input".into()));
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("conflicting duplicate")
        );
    }

    #[test]
    fn reject_nonregular_and_symlink_inputs_outputs_follow_file_links() {
        let fixture = Fixture::new();
        let original = fixture.action();
        let link = fixture.0.join("link");
        symlink(&original.inputs[0].0, &link).unwrap();
        let mut action = original.clone();
        action.inputs[0].0 = link.into();
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("symlink")
        );
        let dirlink = fixture.0.join("dirlink");
        symlink(&fixture.0, &dirlink).unwrap();
        action.inputs[0].0 = dirlink.join("source").into();
        assert!(execute(&fixture.cache(), &action).is_err());
        action.inputs[0].0 = fixture.0.clone().into();
        assert!(execute(&fixture.cache(), &action).is_err());
        action.inputs[0].0 = fixture.0.join("missing").into();
        assert!(execute(&fixture.cache(), &action).is_err());
        for command in [
            format!("rmdir out; ln -s '{}' out", fixture.0.display()),
            "mkdir out/result".into(),
            "mkfifo out/result".into(),
            "ln -s missing out/result".into(),
            format!("ln -s '{}' out/result", fixture.0.display()),
        ] {
            action = original.clone();
            action.command = command;
            assert!(execute(&fixture.cache(), &action).is_err());
            fixture.assert_unpublished();
        }
        // A file output that is a link to a file is the file it resolves to
        // (genuine follows it; review of B112): published as a regular
        // file with that content.
        action = original.clone();
        action.command = format!("ln -s '{}' out/result", original.inputs[0].0.display());
        let done = execute(&fixture.cache(), &action).unwrap();
        let published = fs::symlink_metadata(&done.outputs[0]).unwrap();
        assert!(published.is_file());
        assert_eq!(published.permissions().mode() & 0o7777, OUTPUT_MODE);
        assert_eq!(fs::read(&done.outputs[0]).unwrap(), b"hello\n");
    }

    #[test]
    fn empty_environment_is_only_tmpdir() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        // No native PATH/LANG/LC_ALL defaults (docs/ACTION_ENV.md); bash
        // itself exports PWD, SHLVL and OLDPWD and defines (without
        // exporting) a default PATH.
        action.command = "case \"$(export -p)\" in *' PATH='*) exit 1;; esac && test -z \"${LANG+x}\" && test -z \"${LC_ALL+x}\" && test -z \"${HOME+x}\" && test -z \"${CARGO_HOME+x}\" && [[ $TMPDIR = /* ]] && test -d \"$TMPDIR\" && printf ok > out/result".into();
        assert!(execute(&fixture.cache(), &action).is_ok());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn spawn_retry_is_bounded_and_only_handles_etxtbsy() {
        let mut calls = 0;
        let mut delays = Vec::new();
        let error = retry_spawn::<()>(
            || {
                calls += 1;
                Err(io::Error::from_raw_os_error(26))
            },
            |delay| delays.push(delay.as_millis()),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(26));
        assert_eq!(calls, 8);
        assert_eq!(delays, vec![1, 2, 4, 8, 16, 32, 64]);
        assert_eq!(delays.iter().sum::<u128>(), 127);

        calls = 0;
        delays.clear();
        let result = retry_spawn(
            || {
                calls += 1;
                if calls < 3 {
                    Err(io::Error::from_raw_os_error(26))
                } else {
                    Ok(42)
                }
            },
            |delay| delays.push(delay.as_millis()),
        )
        .unwrap();
        assert_eq!(result, 42);
        assert_eq!(calls, 3);
        assert_eq!(delays, vec![1, 2]);

        for errno in [1, 2, 4, 11, 13, 24] {
            calls = 0;
            let error = retry_spawn::<()>(
                || {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(errno))
                },
                |_| panic!("must not back off for errno {errno}"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
            assert_eq!(calls, 1);
        }
    }

    /// A separate process holding `path` open for writing until dropped.
    #[cfg(target_os = "linux")]
    struct WriterProcess(std::process::Child);

    #[cfg(target_os = "linux")]
    impl WriterProcess {
        fn open(path: &Path) -> Self {
            use std::io::BufRead;
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"exec 3>>"$1" && echo open && exec sleep 600"#)
                .arg("writer")
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "open\n");
            Self(child)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for WriterProcess {
        fn drop(&mut self) {
            // Its descriptors are closed once it can be reaped.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn spawn_retry_recovers_from_real_writable_executable_without_duplicate_execution() {
        let fixture = Fixture::new();
        let action = fixture.direct_action(
            "#!/bin/sh\nprintf 'run\\n' >> \"$1\"\nprintf stdout-message\nprintf stderr-message >&2\n",
        );
        let executable = &action.inputs[0].0;
        let marker = fixture.0.join("ran");
        // The writer lives in a helper process, never in this one: a write
        // descriptor opened here would be inherited by every child another
        // test thread spawns meanwhile and would keep exec busy until those
        // children exec, which on a loaded host outlasted the whole 127 ms
        // retry budget. Killing and reaping the helper removes the only
        // writer, so the retry after the first back-off must succeed.
        let mut writer = Some(WriterProcess::open(executable));
        let mut stdout = create_log(&fixture.0.join("stdout")).unwrap();
        let mut stderr = create_log(&fixture.0.join("stderr")).unwrap();
        let mut command = Command::new(executable);
        command
            .arg(&marker)
            .stdout(Stdio::from(stdout.try_clone().unwrap()))
            .stderr(Stdio::from(stderr.try_clone().unwrap()));
        let mut attempts = 0;
        let mut waits = 0;
        let mut child = retry_spawn(
            || {
                attempts += 1;
                command.spawn()
            },
            |delay| {
                waits += 1;
                assert!(!marker.exists());
                drop(writer.take());
                std::thread::sleep(delay);
            },
        )
        .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!((attempts, waits), (2, 1));
        assert_eq!(fs::read_to_string(marker).unwrap(), "run\n");
        assert_eq!(log_tail(&mut stdout).unwrap(), "stdout-message");
        assert_eq!(log_tail(&mut stderr).unwrap(), "stderr-message");
    }

    #[test]
    fn direct_nonzero_exit_is_not_a_spawn_error_and_is_never_retried() {
        let fixture = Fixture::new();
        let mut action = fixture.direct_action("#!/bin/sh\nprintf run >> \"$1\"\nexit 26\n");
        let marker = fixture.0.join("ran");
        action.arguments = vec![marker.to_str().unwrap().into()];
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(error.contains("failed: (Exit 26): "), "{error}");
        assert_eq!(fs::read_to_string(marker).unwrap(), "run");
        fixture.assert_unpublished();
    }

    #[test]
    fn concurrent_direct_actions_in_distinct_workdirs_run_once() {
        const WORKERS: usize = 16;
        const ROUNDS: usize = 64;
        let barrier = Arc::new(Barrier::new(WORKERS));
        let mut workers = Vec::new();
        for _ in 0..WORKERS {
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                let fixture = Fixture::new();
                let marker = fixture.0.join("executions");
                let mut action = fixture.direct_action(
                    "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$2\"\nprintf '%s' \"$1\" > out/result\n",
                );
                barrier.wait();
                for round in 0..ROUNDS {
                    // Every round gets a fresh cache key and copied executable.
                    action.arguments =
                        vec![round.to_string().into(), marker.to_str().unwrap().into()];
                    let first = execute(&fixture.cache(), &action).unwrap();
                    assert!(!first.cache_hit);
                    assert_eq!(
                        fs::read_to_string(&first.outputs[0]).unwrap(),
                        round.to_string()
                    );
                    assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
                }
                let expected: String = (0..ROUNDS).map(|round| format!("{round}\n")).collect();
                assert_eq!(fs::read_to_string(marker).unwrap(), expected);
            }));
        }
        // Join every worker even if one panics; no background test work leaks.
        let results: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
        assert!(results.into_iter().all(|result| result.is_ok()));
    }

    #[test]
    fn concurrent_same_key_runs_once() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let count = fixture.0.join("count");
        action.command = format!(
            "echo run >> '{}'; sleep 0.1; cat src/input > out/result",
            count.display()
        );
        let barrier = Arc::new(Barrier::new(4));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let action = action.clone();
            let cache = fixture.cache();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                execute(&cache, &action).unwrap()
            }));
        }
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| !r.cache_hit).count(), 1);
        assert_eq!(fs::read_to_string(count).unwrap(), "run\n");
        assert!(results.iter().all(|r| r.outputs == results[0].outputs));
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// B112: a tree output the action left read-only — its root (`chmod
    /// 555`, `chmod -R 555`, skylib's `cp -fR` of a read-only tree without
    /// files), a nested directory holding a file publication replaces by
    /// its store inode, a hardlinked pair in a read-only directory or
    /// unreadable, an unreadable directory — is published like any other: every directory
    /// sealed, every file a store inode, a cache hit the next time.
    #[test]
    fn read_only_tree_outputs_are_published() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.inputs.clear();
        action.outputs = vec!["out/tree".into()];
        action.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        let cases: [(&str, &[&str]); 7] = [
            ("chmod 555 out/tree", &[]),
            (
                "mkdir -p out/tree/sub/deeper && printf a > out/tree/a && printf b > out/tree/sub/b && chmod -R 555 out/tree",
                &["a", "sub", "sub/b", "sub/deeper"],
            ),
            (
                "mkdir -p out/tree/sub/deeper && printf same > out/tree/a && printf same > out/tree/sub/b && chmod 555 out/tree/sub",
                &["a", "sub", "sub/b", "sub/deeper"],
            ),
            (
                "mkdir out/tree/sub && printf l > out/tree/sub/one && ln out/tree/sub/one out/tree/sub/two && chmod 555 out/tree/sub out/tree",
                &["sub", "sub/one", "sub/two"],
            ),
            (
                "mkdir out/tree/sub && printf u > out/tree/sub/f && chmod 000 out/tree/sub",
                &["sub", "sub/f"],
            ),
            // A hardlinked pair the action left unreadable (review: made
            // readable before its private copy).
            (
                "mkdir out/tree/sub && printf z > out/tree/sub/one && ln out/tree/sub/one out/tree/sub/two && chmod 000 out/tree/sub/one",
                &["sub", "sub/one", "sub/two"],
            ),
            (
                "mkdir empty && chmod 555 empty && rm -rf out/tree && cp -fR empty/ out/tree",
                &[],
            ),
        ];
        for (command, entries) in cases {
            action.command = command.into();
            let done = execute(&fixture.cache(), &action)
                .unwrap_or_else(|error| panic!("{command}: {error}"));
            assert!(!done.cache_hit, "{command}");
            let tree = &done.outputs[0];
            assert_eq!(mode(tree), TREE_ROOT_MODE, "{command}");
            let mut found = Vec::new();
            let mut pending = vec![PathBuf::new()];
            while let Some(relative) = pending.pop() {
                for entry in fs::read_dir(tree.join(&relative)).unwrap() {
                    let child = relative.join(entry.unwrap().file_name());
                    let path = tree.join(&child);
                    let metadata = fs::symlink_metadata(&path).unwrap();
                    assert_eq!(mode(&path), OUTPUT_MODE, "{command}: {}", child.display());
                    if metadata.is_dir() {
                        pending.push(child.clone());
                    } else {
                        assert!(metadata.is_file(), "{command}: {}", child.display());
                        // A store inode: the blob's other link.
                        assert!(metadata.nlink() >= 2, "{command}: {}", child.display());
                    }
                    found.push(child.display().to_string());
                }
            }
            found.sort();
            assert_eq!(found, entries, "{command}");
            if command.contains("same") {
                // The file in the read-only directory was replaced by the
                // store inode its first copy became.
                let (a, b) = (
                    fs::metadata(tree.join("a")).unwrap(),
                    fs::metadata(tree.join("sub/b")).unwrap(),
                );
                assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()), "{command}");
            }
            assert!(
                execute(&fixture.cache(), &action).unwrap().cache_hit,
                "{command}"
            );
        }
        // Removing cache entries with read-only directories works.
        drop(fixture);
    }

    /// [`owner_writable_directory`] gives a directory its owner's `rwx`
    /// (an unreadable one too) and never changes what a link leads to, nor
    /// a file.
    #[test]
    fn owner_writable_directories_never_follow_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let read_only = root.join("read-only");
        let unreadable = root.join("unreadable");
        let target = root.join("target");
        let file = root.join("file");
        for directory in [&read_only, &unreadable, &target] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(&file, b"f").unwrap();
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        owner_writable_directory(&read_only).unwrap();
        owner_writable_directory(&unreadable).unwrap();
        owner_writable_directory(&root.join("link")).unwrap();
        owner_writable_directory(&file).unwrap();
        owner_writable_directory(&root.join("missing")).unwrap();
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&read_only), 0o755);
        assert_eq!(mode(&unreadable), 0o700);
        assert_eq!(mode(&target), 0o555);
        assert_eq!(mode(&file), 0o444);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        // Entries their owner cannot open (review NIT 3): a link at the
        // path is never followed.
        let closed_directory = root.join("closed-directory");
        let closed_file = root.join("closed-file");
        fs::create_dir(&closed_directory).unwrap();
        fs::write(&closed_file, b"c").unwrap();
        for path in [&closed_directory, &closed_file] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        std::os::unix::fs::symlink(&closed_directory, root.join("to-directory")).unwrap();
        std::os::unix::fs::symlink(&closed_file, root.join("to-file")).unwrap();
        owner_writable_directory(&root.join("to-directory")).unwrap();
        chmod_unopenable(
            &root.join("to-directory"),
            rustix::fs::FileType::Directory,
            |m| m | 0o700,
        )
        .unwrap();
        chmod_unopenable(
            &root.join("to-file"),
            rustix::fs::FileType::RegularFile,
            |m| m | 0o400,
        )
        .unwrap();
        assert_eq!(mode(&closed_directory), 0o000);
        assert_eq!(mode(&closed_file), 0o000);
        // A file asked for as a directory (and the reverse) is left alone.
        chmod_unopenable(&closed_file, rustix::fs::FileType::Directory, |m| m | 0o700).unwrap();
        assert_eq!(mode(&closed_file), 0o000);
        chmod_unopenable(&closed_file, rustix::fs::FileType::RegularFile, |m| {
            m | 0o400
        })
        .unwrap();
        assert_eq!(mode(&closed_file), 0o400);
        owner_writable_directory(&closed_directory).unwrap();
        assert_eq!(mode(&closed_directory), 0o700);
    }

    #[test]
    fn tree_outputs_are_published_keyed_and_staged_as_tree_inputs() {
        let fixture = Fixture::new();
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into()];
        producer.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        producer.command =
            "test -d out/tree && mkdir -p out/tree/sub/empty && printf a > out/tree/a && printf b > out/tree/sub/b && chmod 600 out/tree/a".into();
        let first = execute(&fixture.cache(), &producer).unwrap();
        let tree = &first.outputs[0];
        assert_eq!(mode(tree), TREE_ROOT_MODE);
        for (name, expected) in [
            ("a", OUTPUT_MODE),
            ("sub", OUTPUT_MODE),
            ("sub/b", OUTPUT_MODE),
            ("sub/empty", OUTPUT_MODE),
        ] {
            assert_eq!(mode(&tree.join(name)), expected, "{name}");
        }
        assert_eq!(
            first.trees[&0],
            [PathBuf::from("a"), PathBuf::from("sub/b")]
        );
        let hit = execute(&fixture.cache(), &producer).unwrap();
        assert!(hit.cache_hit);
        assert_eq!(hit.trees, first.trees);
        // Tampering with a published tree entry rebuilds it.
        fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(tree.join("sub/b"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(tree.join("sub/b"), "tampered").unwrap();
        assert!(!execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(fs::read(tree.join("sub/b")).unwrap(), b"b");
        // A consumer stages the tree; its key covers the tree contents.
        let mut consumer = fixture.action();
        consumer.inputs = vec![(tree.clone().into(), "in/tree".into())].into();
        consumer.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/tree")]);
        consumer.command =
            "cat in/tree/a in/tree/sub/b > out/result; test -d in/tree/sub/empty".into();
        let consumed = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(fs::read(&consumed.outputs[0]).unwrap(), b"ab");
        producer.command = producer.command.replace("printf b", "printf c");
        let changed = execute(&fixture.cache(), &producer).unwrap();
        consumer.inputs = vec![(changed.outputs[0].clone().into(), "in/tree".into())].into();
        let reconsumed = execute(&fixture.cache(), &consumer).unwrap();
        assert!(!reconsumed.cache_hit);
        assert_eq!(fs::read(&reconsumed.outputs[0]).unwrap(), b"ac");
        // Without the tree flag a directory input is still rejected.
        consumer.extra.tree_inputs.clear();
        assert!(
            execute(&fixture.cache(), &consumer)
                .unwrap_err()
                .contains("expected regular file")
        );
        // Removing a cache entry with read-only directories works.
        drop(fixture);
    }

    /// Links that do not resolve to a regular file or directory fail the
    /// action with Bazel's validation errors
    /// (TreeArtifactValue.visitTree, reportOutputTreeArtifactErrors), the
    /// cycles at once; nothing is published.
    #[test]
    fn tree_outputs_reject_invalid_links_and_missing_directories() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.inputs.clear();
        action.outputs = vec!["bazel-out/k8-fastbuild/bin/pkg/tree".into()];
        action.extra.tree_outputs = BTreeSet::from([action.outputs[0].clone()]);
        let invalid = "error while validating output tree artifact pkg/tree: ";
        for (command, expected) in [
            ("ln -s missing $T/y", "child y is a dangling symbolic link"),
            (
                "mkdir $T/sub && ln -s ../../gone $T/sub/y",
                "child sub/y is a dangling symbolic link; its target '../../gone' lies outside the tree",
            ),
            (
                "ln -s /nonexistent/tree-target $T/y",
                "child y is a dangling symbolic link",
            ),
            // The action's work directory is gone once the action ran.
            (
                "printf t > ../t && ln -s \"$(cd .. && pwd)/t\" $T/y",
                "child y is a dangling symbolic link; its absolute target lies in the action's sandbox or temporary directory",
            ),
            (
                "ln -s /dev/null $T/null",
                "child null has an unsupported type",
            ),
            ("mkfifo $T/fifo", "child fifo has an unsupported type"),
            (
                "ln -s b $T/a && ln -s a $T/b",
                "/a (Too many levels of symbolic links)",
            ),
            (
                "printf r > $T/r && ln -s . $T/self",
                "/self (Too many levels of symbolic links)",
            ),
            (
                "mkdir $T/sub && ln -s .. $T/sub/up",
                "/sub/up (Too many levels of symbolic links)",
            ),
            (
                "mkdir $T/sub && ln -s ../.. $T/sub/out",
                "/sub/out/tree (Too many levels of symbolic links)",
            ),
        ] {
            action.command = format!("T=bazel-out/k8-fastbuild/bin/pkg/tree; {command}");
            // Reported like genuine's checkOutputs (B112): the validation
            // error, then the action's failure.
            let (result, printed) =
                crate::action_console::capture_problems(|| execute(&fixture.cache(), &action));
            let error = result.unwrap_err();
            assert!(
                crate::action_console::is_reported(&error)
                    && error.contains("failed: not all outputs were created or valid"),
                "{command}: {error}"
            );
            let [problem] = printed.as_slice() else {
                panic!("{command}: {printed:?}");
            };
            // ELOOP names the link's absolute path, like genuine's.
            let found = if expected.starts_with('/') {
                problem.contains(&format!("{invalid}/")) && problem.contains(expected)
            } else {
                problem.contains(&format!("{invalid}{expected}"))
            };
            assert!(found, "{command}: {problem}");
            fixture.assert_unpublished();
        }
        action.command = "rmdir bazel-out/k8-fastbuild/bin/pkg/tree && printf x > bazel-out/k8-fastbuild/bin/pkg/tree".into();
        let (result, printed) =
            crate::action_console::capture_problems(|| execute(&fixture.cache(), &action));
        assert!(crate::action_console::is_reported(&result.unwrap_err()));
        assert!(
            printed.len() == 1 && printed[0].contains("expected directory"),
            "{printed:?}"
        );
        fixture.assert_unpublished();
    }

    #[cfg(target_os = "linux")]
    fn entries(tree: &Path) -> Vec<(String, char, u32)> {
        let mut found = Vec::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs::read_dir(tree.join(&relative)).unwrap() {
                let child = relative.join(entry.unwrap().file_name());
                let metadata = fs::symlink_metadata(tree.join(&child)).unwrap();
                let kind = if metadata.file_type().is_symlink() {
                    'l'
                } else if metadata.is_dir() {
                    pending.push(child.clone());
                    'd'
                } else {
                    'f'
                };
                found.push((child.display().to_string(), kind, mode(&tree.join(&child))));
            }
        }
        found.sort();
        found
    }

    /// The rules_oci shapes and every link that resolves: the tree's files
    /// are what the links resolve to at the links' paths (with the target's
    /// executable bits, never chmod'ed), its directories include linked
    /// ones; the published tree holds them as store inodes and real
    /// directories (no links), is valid on reuse and is rebuilt when damaged;
    /// a consumer stages exactly that.
    // Linux only: uses GNU realpath --relative-to.
    #[cfg(target_os = "linux")]
    #[test]
    fn tree_outputs_follow_symlinks_and_publish_what_they_resolve_to() {
        let fixture = Fixture::new();
        let source = fixture.0.join("data.txt");
        fs::write(&source, b"data\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
        let tool = fixture.0.join("tool.sh");
        write_executable_script(&tool, "#!/bin/sh\necho tool\n", 0o755);
        let host = fixture.0.join("host.txt");
        fs::write(&host, b"host\n").unwrap();
        fs::set_permissions(&host, fs::Permissions::from_mode(0o600)).unwrap();
        let mut producer = fixture.action();
        producer.inputs = vec![
            (source.clone().into(), "pkg/data.txt".into()),
            (tool.clone().into(), "pkg/tool.sh".into()),
        ]
        .into();
        let tree_path = PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/image");
        producer.outputs = vec![tree_path.clone()];
        producer.extra.tree_outputs = BTreeSet::from([tree_path.clone()]);
        producer.command = format!(
            "set -e; T={}; mkdir -p $T/blobs/sha256 $T/real/deeper $T/empty
ln -s \"$(realpath --relative-to=$T/blobs/sha256 pkg/data.txt --no-symlinks)\" $T/blobs/sha256/layer
ln -s ../../../../../pkg/tool.sh $T/tool
printf a > $T/a.txt; chmod 644 $T/a.txt; ln -s a.txt $T/alias.txt; ln -s alias.txt $T/chain.txt
printf f > $T/real/f; printf g > $T/real/deeper/g; ln -s f $T/real/f2; ln -s real $T/alias
ln -s empty $T/empty_alias; ln -s '{}' $T/host",
            tree_path.display(),
            host.display()
        );
        let first = execute(&fixture.cache(), &producer).unwrap();
        let tree = &first.outputs[0];
        let names = [
            "a.txt",
            "alias.txt",
            "alias/deeper/g",
            "alias/f",
            "alias/f2",
            "blobs/sha256/layer",
            "chain.txt",
            "host",
            "real/deeper/g",
            "real/f",
            "real/f2",
            "tool",
        ];
        assert_eq!(first.trees[&0], names.map(PathBuf::from));
        // Published: no links, directories real, files their blobs with
        // the resolved file's executable bits.
        let directory = |name: &str| (name.to_owned(), 'd', OUTPUT_MODE);
        let file = |name: &str, mode: u32| (name.to_owned(), 'f', mode);
        assert_eq!(
            entries(tree),
            [
                file("a.txt", OUTPUT_MODE),
                directory("alias"),
                file("alias.txt", OUTPUT_MODE),
                directory("alias/deeper"),
                file("alias/deeper/g", OUTPUT_MODE),
                file("alias/f", OUTPUT_MODE),
                file("alias/f2", OUTPUT_MODE),
                directory("blobs"),
                directory("blobs/sha256"),
                file("blobs/sha256/layer", 0o444),
                file("chain.txt", OUTPUT_MODE),
                directory("empty"),
                directory("empty_alias"),
                file("host", 0o444),
                directory("real"),
                directory("real/deeper"),
                file("real/deeper/g", OUTPUT_MODE),
                file("real/f", OUTPUT_MODE),
                file("real/f2", OUTPUT_MODE),
                file("tool", OUTPUT_MODE),
            ]
        );
        for (name, content) in [
            ("blobs/sha256/layer", &b"data\n"[..]),
            ("tool", b"#!/bin/sh\necho tool\n"),
            ("chain.txt", b"a"),
            ("alias/f2", b"f"),
            ("host", b"host\n"),
        ] {
            assert_eq!(fs::read(tree.join(name)).unwrap(), content, "{name}");
        }
        assert_eq!(
            ino(&tree.join("blobs/sha256/layer")),
            ino(&blob(&fixture, b"data\n", 0o444))
        );
        assert_eq!(ino(&tree.join("alias/f")), ino(&tree.join("real/f")));
        // Neither the link targets outside the tree nor its sources changed.
        assert_eq!(mode(&host), 0o600);
        assert_eq!(mode(&source), 0o644);
        // The manifest records the modes that are not OUTPUT_MODE.
        let manifest: Manifest = serde_json::from_slice(
            &fs::read(tree.ancestors().nth(6).unwrap().join("manifest.json")).unwrap(),
        )
        .unwrap();
        let recorded = &manifest.outputs[0].tree.as_ref().unwrap().modes;
        assert_eq!(
            recorded,
            &[(hex(b"blobs/sha256/layer"), 0o444), (hex(b"host"), 0o444)]
        );
        // The memo holds what a fresh read of the published tree finds.
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let fresh = read_tree(tree, Some(&root), TreeRead::Published).unwrap();
        assert!(*memoized_tree(tree).unwrap() == fresh);
        assert!(fresh.links.is_empty());
        let hit = execute(&fixture.cache(), &producer).unwrap();
        assert!(hit.cache_hit);
        assert_eq!(hit.trees, first.trees);
        // A consumer stages the tree: the linked files at their paths.
        let mut consumer = fixture.action();
        consumer.id = "consumer".into();
        consumer.inputs = vec![(tree.clone().into(), "in/image".into())].into();
        consumer.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/image")]);
        consumer.command = "cd in/image; for f in blobs/sha256/layer tool alias/deeper/g host; do \
             if [ -x $f ]; then x=x; else x=-; fi; echo \"$f $x $(cat $f)\"; done > ../../out/result; \
             test -d empty_alias && test ! -L alias"
            .into();
        let consumed = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(
            fs::read_to_string(&consumed.outputs[0]).unwrap(),
            "blobs/sha256/layer - data\ntool x #!/bin/sh\necho tool\nalias/deeper/g x g\nhost - host\n"
        );
        // Damage is found on reuse: a changed mode, a link again.
        set_mode(&tree.join("blobs/sha256"), 0o755).unwrap();
        set_mode(&tree.join("blobs/sha256/layer"), 0o555).unwrap();
        assert!(!execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(mode(&tree.join("blobs/sha256/layer")), 0o444);
        set_mode(tree, 0o755).unwrap();
        fs::remove_file(tree.join("a.txt")).unwrap();
        symlink("real/f", tree.join("a.txt")).unwrap();
        set_mode(tree, TREE_ROOT_MODE).unwrap();
        assert!(!execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(entries(tree)[0], file("a.txt", OUTPUT_MODE));
        assert!(execute(&fixture.cache(), &consumer).unwrap().cache_hit);
    }

    /// A link to another output of the same action (a file, or a file of
    /// another tree output) shows that output as published (OUTPUT_MODE),
    /// whatever the order of the outputs.
    #[test]
    fn tree_links_to_other_outputs_see_their_final_mode() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.inputs.clear();
        action.outputs = vec!["out/a".into(), "out/b".into(), "out/z.txt".into()];
        action.extra.tree_outputs =
            BTreeSet::from([PathBuf::from("out/a"), PathBuf::from("out/b")]);
        // out/b also links into out/a, which is published first.
        action.command = "printf z > out/z.txt; chmod 644 out/z.txt; printf b > out/b/own; chmod 600 out/b/own; \
             printf a > out/a/own; ln -s ../z.txt out/a/z; ln -s ../b/own out/a/b; ln -s ../a/z out/b/z; \
             ln -s ../a/own out/b/a"
            .into();
        let result = execute(&fixture.cache(), &action).unwrap();
        for (tree, name, content) in [
            (0, "z", "z"),
            (0, "b", "b"),
            (1, "z", "z"),
            (1, "own", "b"),
            (1, "a", "a"),
        ] {
            let path = result.outputs[tree].join(name);
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            assert_eq!(mode(&path), OUTPUT_MODE, "{}", path.display());
        }
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    /// A runfile read by content (a test's) is a file, or a tree's files
    /// (none for an empty tree), also through a symlink output of a tree.
    #[test]
    fn content_sources_are_files_or_the_files_of_trees() {
        let fixture = Fixture::new();
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into(), "out/empty".into(), "out/file".into()];
        producer.extra.tree_outputs =
            BTreeSet::from([PathBuf::from("out/tree"), PathBuf::from("out/empty")]);
        producer.command =
            "printf a > out/tree/a; mkdir out/tree/d; ln -s ../a out/tree/d/b; printf f > out/file"
                .into();
        let produced = execute(&fixture.cache(), &producer).unwrap();
        let mut link = fixture.action();
        link.id = "tree-link".into();
        link.command.clear();
        link.inputs = vec![(produced.outputs[0].clone().into(), "in/tree".into())].into();
        link.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/tree")]);
        link.outputs = vec!["out/link".into()];
        link.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/link")]);
        link.extra.transform = Some(Transform::Symlink {
            target: "in/tree".into(),
            require_executable: false,
            progress: "Creating symlink".into(),
        });
        let linked = execute(&fixture.cache(), &link).unwrap();
        let digest_a = digest(b"a").hex();
        for tree in [&produced.outputs[0], &linked.outputs[0]] {
            let ContentSource::Tree(files) = read_content_source(&fixture.cache(), tree).unwrap()
            else {
                panic!("a tree");
            };
            let files: Vec<(PathBuf, String, bool)> = files
                .into_iter()
                .map(|(name, input)| (name, input.digest(), input.executable()))
                .collect();
            assert_eq!(
                files,
                [
                    (PathBuf::from("a"), digest_a.clone(), true),
                    (PathBuf::from("d/b"), digest_a.clone(), true)
                ]
            );
        }
        let ContentSource::FilelessTree(directories) =
            read_content_source(&fixture.cache(), &produced.outputs[1]).unwrap()
        else {
            panic!("an empty tree");
        };
        assert!(directories.is_empty());
        let ContentSource::File(file) =
            read_content_source(&fixture.cache(), &produced.outputs[2]).unwrap()
        else {
            panic!("a file");
        };
        assert_eq!(file.digest(), digest(b"f").hex());
    }

    /// A tree input that is no published output (here a directory of the
    /// fixture) is read with its links followed; a published tree has none.
    #[test]
    fn tree_inputs_follow_links_and_published_trees_reject_them() {
        let fixture = Fixture::new();
        let tree = fixture.0.join("dir");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/x"), b"x").unwrap();
        symlink("sub", tree.join("link")).unwrap();
        let read = read_tree(&tree, None, TreeRead::Input).unwrap();
        assert_eq!(
            read.files.keys().collect::<Vec<_>>(),
            [Path::new("link/x"), Path::new("sub/x")]
        );
        assert_eq!(read.files[Path::new("link/x")].path, tree.join("sub/x"));
        assert_eq!(read.links, BTreeSet::from([PathBuf::from("link")]));
        let Err(error) = read_tree(&tree, None, TreeRead::Published) else {
            panic!("a link in a published tree");
        };
        assert_eq!(
            error,
            format!(
                "published tree artifact entry '{}' is a symlink",
                tree.join("link").display()
            )
        );
        symlink("gone", tree.join("sub/y")).unwrap();
        let Err(error) = read_tree(&tree, None, TreeRead::Input) else {
            panic!("a dangling link");
        };
        // The walk reaches `sub` before the link to it.
        assert_eq!(
            error,
            format!(
                "tree '{}': child sub/y is a dangling symbolic link",
                tree.display()
            )
        );
    }

    /// Serializes the tests that forget the process-wide source directory
    /// memo, so that one test's forgetting never interleaves with another's
    /// reads.
    fn source_directory_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget the per-process source directory memo (a command reads a
    /// source directory once; these tests change one within the process).
    fn forget_source_directories() {
        let mut memo = source_directory_memo()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        memo.slots.clear();
        memo.entries = 0;
    }

    /// A source directory with files (one executable), a subdirectory, an
    /// empty directory, links to a file and a directory and a dangling link.
    fn source_tree(root: &Path) -> PathBuf {
        let dir = root.join("srcdir");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(dir.join("a.txt"), "a\n").unwrap();
        fs::set_permissions(dir.join("a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(dir.join("sub/b.txt"), "b\n").unwrap();
        fs::write(dir.join("x.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.join("x.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("a.txt", dir.join("link_a")).unwrap();
        std::os::unix::fs::symlink("sub", dir.join("link_sub")).unwrap();
        std::os::unix::fs::symlink("missing.txt", dir.join("dangling")).unwrap();
        dir
    }

    #[test]
    fn source_directory_inputs_are_staged_and_keyed_by_content() {
        let _lock = source_directory_test_lock();
        let fixture = Fixture::new();
        let dir = source_tree(&fixture.0);
        let mut action = fixture.action();
        action.inputs = vec![(dir.clone().into(), "in/dir".into())].into();
        action.extra.source_directories = BTreeSet::from([PathBuf::from("in/dir")]);
        action.command = [
            "cd in/dir",
            "test ! -L . && test ! -L link_a && test ! -L link_sub",
            "test -x x.sh && test -d empty && test -L dangling",
            "{ cat a.txt link_a sub/b.txt link_sub/b.txt; readlink dangling; test -x a.txt && echo x || echo -; } > ../../out/result",
        ]
        .join(" && ");
        let first = execute(&fixture.cache(), &action).unwrap();
        assert!(!first.cache_hit);
        assert_eq!(
            fs::read(&first.outputs[0]).unwrap(),
            b"a\na\nb\nb\nmissing.txt\n-\n"
        );
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // A new process sees an unchanged directory: the same key.
        forget_source_directories();
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // touch changes no content.
        let file = fs::File::open(dir.join("sub/b.txt")).unwrap();
        file.set_modified(SystemTime::now()).unwrap();
        forget_source_directories();
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        // Content, an empty directory, a link's target text, executable
        // bits: each is a new key.
        let changes: [&dyn Fn(); 4] = [
            &|| fs::write(dir.join("sub/b.txt"), "c\n").unwrap(),
            &|| fs::create_dir(dir.join("empty/inner")).unwrap(),
            &|| {
                fs::remove_file(dir.join("dangling")).unwrap();
                std::os::unix::fs::symlink("other.txt", dir.join("dangling")).unwrap();
            },
            &|| fs::set_permissions(dir.join("a.txt"), fs::Permissions::from_mode(0o755)).unwrap(),
        ];
        for (index, change) in changes.iter().enumerate() {
            change();
            forget_source_directories();
            assert!(
                !execute(&fixture.cache(), &action).unwrap().cache_hit,
                "change {index}"
            );
        }
        let result = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::read(&result.outputs[0]).unwrap(),
            b"a\na\nc\nc\nother.txt\nx\n"
        );
        // Within one process the first read is kept, like Bazel's per-build
        // value: a later change is not seen until the next command.
        fs::set_permissions(dir.join("a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        forget_source_directories();
        let kept = execute(&fixture.cache(), &action).unwrap();
        fs::write(dir.join("a.txt"), "changed\n").unwrap();
        let again = execute(&fixture.cache(), &action).unwrap();
        assert!(again.cache_hit);
        assert_eq!(again.outputs, kept.outputs);
        // Without the source directory flag a directory input is rejected.
        action.extra.source_directories.clear();
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("expected regular file")
        );
        forget_source_directories();
    }

    #[test]
    fn source_directory_reads_fail_on_link_cycles_and_special_entries() {
        let fixture = Fixture::new();
        let dir = fixture.0.join("loop");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("..", dir.join("up")).unwrap();
        let error = read_source_directory(&dir, None).err().unwrap();
        assert!(
            error.ends_with("up': Infinite symlink expansion"),
            "{error}"
        );
        let cycle = fixture.0.join("cycle");
        fs::create_dir_all(&cycle).unwrap();
        std::os::unix::fs::symlink("b", cycle.join("a")).unwrap();
        std::os::unix::fs::symlink("a", cycle.join("b")).unwrap();
        let error = read_source_directory(&cycle, None).err().unwrap();
        assert!(error.ends_with("a': Symlink cycle"), "{error}");
        let special = fixture.0.join("special");
        fs::create_dir_all(&special).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(special.join("s")).unwrap();
        let error = read_source_directory(&special, None).err().unwrap();
        assert!(
            error.contains("is not a regular file, directory or symlink"),
            "{error}"
        );
        // A directory through a linked ancestor is no source directory path.
        std::os::unix::fs::symlink(&dir, fixture.0.join("linked")).unwrap();
        let error = read_source_directory(&fixture.0.join("linked/sub"), None)
            .err()
            .unwrap();
        assert!(error.contains("symlink is not allowed"), "{error}");
    }

    /// MerkleTreeComputer.explodeDirectory: a source directory enters the
    /// remote input root as its files at their paths (links followed, no
    /// empty directories), exactly like those files as separate inputs; a
    /// dangling link is not supported.
    #[test]
    fn source_directories_enter_the_remote_input_root_as_their_files() {
        let _lock = source_directory_test_lock();
        let fixture = Fixture::new();
        let dir = source_tree(&fixture.0);
        fs::remove_file(dir.join("dangling")).unwrap();
        let mut action = fixture.action();
        action.inputs = vec![(dir.clone().into(), "in/dir".into())].into();
        action.extra.source_directories = BTreeSet::from([PathBuf::from("in/dir")]);
        let directory_key = remote_action(&action, &prepare(&action, None).unwrap(), true, &[])
            .unwrap()
            .0
            .key;
        let mut files = fixture.action();
        files.inputs = [
            ("a.txt", "a.txt"),
            ("a.txt", "link_a"),
            ("sub/b.txt", "sub/b.txt"),
            ("sub/b.txt", "link_sub/b.txt"),
            ("x.sh", "x.sh"),
        ]
        .iter()
        .map(|(source, name)| {
            (
                dir.join(source).into(),
                Path::new("in/dir").join(name).into(),
            )
        })
        .collect();
        let files_key = remote_action(&files, &prepare(&files, None).unwrap(), true, &[])
            .unwrap()
            .0
            .key;
        assert_eq!(directory_key, files_key);
        std::os::unix::fs::symlink("missing.txt", dir.join("dangling")).unwrap();
        forget_source_directories();
        let error = remote_action(&action, &prepare(&action, None).unwrap(), true, &[])
            .err()
            .unwrap();
        assert_eq!(
            error,
            "The file type of 'in/dir/dangling' is not supported."
        );
        forget_source_directories();
    }

    #[test]
    fn live_source_directories_are_links_checked_after_the_test() {
        let _lock = source_directory_test_lock();
        let fixture = Fixture::new();
        let dir = source_tree(&fixture.0);
        let input = read_content_input(&fixture.cache(), &dir).unwrap();
        let link = fixture.0.join("execroot/r/dir");
        let live = link_live_directory(&fixture.cache(), &dir, &input, &link).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), dir);
        assert!(live.unchanged(&fixture.cache()));
        // An edit the per-process source directory memo has not seen.
        fs::write(dir.join("a.txt"), "changed\n").unwrap();
        assert!(!live.unchanged(&fixture.cache()));
        forget_source_directories();
    }

    #[test]
    fn test_inputs_with_two_contents_at_one_path_fail() {
        let fixture = Fixture::new();
        let a = fixture.0.join("a.txt");
        let b = fixture.0.join("b.txt");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let a = read_content_input(&fixture.cache(), &a).unwrap();
        let b = read_content_input(&fixture.cache(), &b).unwrap();
        let execroot = fixture.0.join("execroot");
        let same = PathBuf::from("bazel-out/k8-fastbuild/bin/x");
        // The same content twice is one input.
        stage_test_inputs(
            &fixture.cache(),
            vec![(a.clone(), same.clone()), (a.clone(), same.clone())],
            &[],
            &execroot,
        )
        .unwrap();
        let error = stage_test_inputs(
            &fixture.cache(),
            vec![(a, same.clone()), (b, same)],
            &[],
            &fixture.0.join("execroot2"),
        )
        .err()
        .unwrap();
        assert_eq!(
            error,
            "internal error: two different test inputs at 'bazel-out/k8-fastbuild/bin/x'"
        );
    }

    #[test]
    fn content_inputs_read_and_stage_source_directories() {
        let _lock = source_directory_test_lock();
        let fixture = Fixture::new();
        let dir = source_tree(&fixture.0);
        let input = read_content_input(&fixture.cache(), &dir).unwrap();
        assert!(!input.executable());
        let digest = input.digest();
        let execroot = fixture.0.join("execroot");
        stage_content_inputs(&fixture.cache(), &[(input, "r/dir".into())], &execroot).unwrap();
        assert_eq!(
            fs::read(execroot.join("r/dir/link_sub/b.txt")).unwrap(),
            b"b\n"
        );
        assert!(execroot.join("r/dir/empty").is_dir());
        assert_eq!(
            fs::read_link(execroot.join("r/dir/dangling")).unwrap(),
            Path::new("missing.txt")
        );
        fs::write(dir.join("a.txt"), "changed\n").unwrap();
        forget_source_directories();
        assert_ne!(
            read_content_input(&fixture.cache(), &dir).unwrap().digest(),
            digest
        );
        forget_source_directories();
    }

    fn tree_walks() -> u64 {
        TREE_WALKS.with(std::cell::Cell::get)
    }

    fn full_ancestor_walks() -> u64 {
        FULL_ANCESTOR_WALKS.with(std::cell::Cell::get)
    }

    /// File paths of a tree, which Input equality ignores.
    fn tree_paths(tree: &Tree) -> Vec<&Path> {
        tree.files
            .values()
            .map(|input| input.path.as_path())
            .collect()
    }

    /// Wait until the filesystem clock (a probe file's change time in
    /// `scratch`, on the filesystem of `tree`) is past the modification and
    /// change times of every directory of `tree`: any later change of a
    /// directory then shows in its stamp, as it does for the settled
    /// directories the product stamps.
    fn wait_past_directory_times(scratch: &Path, tree: &Path) {
        use std::os::unix::fs::MetadataExt;
        let mut latest = (i64::MIN, i64::MIN);
        let mut pending = vec![tree.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let metadata = fs::symlink_metadata(&directory).unwrap();
            latest = latest
                .max((metadata.mtime(), metadata.mtime_nsec()))
                .max((metadata.ctime(), metadata.ctime_nsec()));
            for entry in fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        let probe = scratch.join("clock-probe");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // Created afresh: its change time is the clock's now.
            fs::write(&probe, b"").unwrap();
            let metadata = fs::metadata(&probe).unwrap();
            fs::remove_file(&probe).unwrap();
            if (metadata.ctime(), metadata.ctime_nsec()) > latest {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "filesystem clock stalled"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// docs/HARDLINK_STAGING.md, "Cache checks of published trees": a
    /// valid tree's settled directories are stamped next to its manifest;
    /// later checks inspect only the directories (no walk), take the files
    /// from the manifest and the stamp, and any entry added, removed or
    /// renamed in any directory of the tree fails the stamp: the full
    /// check finds the damage and the entry is published again.
    #[test]
    fn published_trees_are_checked_by_their_directory_stamps() {
        let fixture = Fixture::new();
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into()];
        producer.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        producer.command =
            "mkdir -p out/tree/sub/deep && printf a > out/tree/a && printf b > out/tree/sub/b && printf c > out/tree/sub/deep/c".into();
        let first = execute(&fixture.cache(), &producer).unwrap();
        let tree = first.outputs[0].clone();
        let entry = tree.ancestors().nth(3).unwrap().to_path_buf();
        let stamps = entry.join(tree_stamps::FILE_NAME);
        // Directories just written are not settled: no stamp.
        assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert!(!stamps.exists());
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(true));
        let walks = tree_walks();
        let hit = execute(&fixture.cache(), &producer).unwrap();
        assert!(hit.cache_hit);
        assert!(stamps.exists());
        // The unlocked check found the stamps missing, the locked one
        // wrote them: two walks (one elsewhere: only Linux has the
        // unlocked check, for concurrent collections). The previous
        // check's lock is released explicitly ([`HeldLock`]): a child
        // process another test forks meanwhile cannot keep it busy and
        // skip the unlocked check
        // (checks_after_a_locked_check_take_the_shared_check_while_threads_spawn).
        assert_eq!(
            tree_walks(),
            walks + if cfg!(target_os = "linux") { 2 } else { 1 }
        );
        let stamped = fs::metadata(&stamps).unwrap().modified().unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let walked = read_tree(&tree, Some(&root), TreeRead::Published).unwrap();
        for _ in 0..2 {
            let walks = tree_walks();
            let again = execute(&fixture.cache(), &producer).unwrap();
            assert!(again.cache_hit);
            assert_eq!(again.trees, first.trees);
            // No walk, nothing written, and the stamped tree is exactly the
            // walked one (paths, digests, sizes and modes).
            assert_eq!(tree_walks(), walks);
            assert_eq!(fs::metadata(&stamps).unwrap().modified().unwrap(), stamped);
            let memoized = memoized_tree(&tree).unwrap();
            assert!(*memoized == walked);
            assert_eq!(tree_paths(&memoized), tree_paths(&walked));
            for (name, input) in &walked.files {
                assert_eq!(memoized.files[name].size, input.size, "{}", name.display());
            }
        }
        // Damage in any directory of the tree, at any depth, is caught.
        type Damage<'a> = (&'a str, &'a dyn Fn(&Path));
        let damage: [Damage; 4] = [
            ("sub/deep", &|dir| {
                fs::write(dir.join("extra"), "x").unwrap()
            }),
            ("sub", &|dir| fs::remove_file(dir.join("b")).unwrap()),
            ("", &|dir| {
                fs::rename(dir.join("a"), dir.join("renamed")).unwrap()
            }),
            ("sub/deep", &|dir| {
                fs::remove_file(dir.join("c")).unwrap();
                fs::write(dir.join("c"), "c").unwrap();
            }),
        ];
        for (directory, damage) in damage {
            // SETTLE_ALL stands in for the racy margin the product requires
            // (crate::dir_stamps::DirectoryStamp::settled): a stamped
            // directory's times are older than any later change. Without
            // it a change in the same filesystem clock tick as the stamp
            // leaves the directory's times unchanged.
            wait_past_directory_times(&fixture.0, &tree);
            let directory = tree.join(directory);
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
            damage(&directory);
            fs::set_permissions(&directory, fs::Permissions::from_mode(OUTPUT_MODE)).unwrap();
            let rebuilt = execute(&fixture.cache(), &producer).unwrap();
            assert!(!rebuilt.cache_hit, "{}", directory.display());
            assert_eq!(fs::read(tree.join("sub/deep/c")).unwrap(), b"c");
            assert!(!tree.join("sub/deep/extra").exists());
            // The republished tree is stamped again by a later check.
            assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
            assert!(stamps.exists());
        }
        // A stamp file of another manifest, or a corrupt one, is ignored.
        fs::write(&stamps, b"BZRSTSTP corrupt").unwrap();
        let walks = tree_walks();
        assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(
            tree_walks(),
            walks + if cfg!(target_os = "linux") { 2 } else { 1 }
        );
        let walks = tree_walks();
        assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(tree_walks(), walks);
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(false));
    }

    /// An action lock is released when its holder drops it, although a
    /// child process forked meanwhile still shares the descriptor's open
    /// file description (a `dup` stands in for the inherited copy).
    #[test]
    fn held_locks_are_released_although_a_child_shares_the_descriptor() {
        let fixture = Fixture::new();
        let path = fixture.0.join("key.lock");
        for explicit in [false, true] {
            let lock = open_lock(&path).unwrap();
            FileExt::lock_exclusive(&lock).unwrap();
            let inherited = lock.try_clone().unwrap();
            if explicit {
                drop(HeldLock::new(lock));
            } else {
                drop(lock);
            }
            let other = File::open(&path).unwrap();
            // Only the explicit release frees it while the copy is open.
            assert_eq!(FileExt::try_lock_shared(&other).is_ok(), explicit);
            drop(inherited);
            drop(other);
        }
    }

    /// The flake of [`published_trees_are_checked_by_their_directory_stamps`]:
    /// while other threads spawn processes, a check right after a locked
    /// one still takes the shared (unlocked) check, so a corrupt stamp
    /// file costs exactly its two walks (before [`HeldLock`], the previous
    /// check's exclusive lock, kept by a forked child's inherited
    /// descriptor until its exec, made the shared check busy in about one
    /// round of eight).
    #[test]
    fn checks_after_a_locked_check_take_the_shared_check_while_threads_spawn() {
        use std::sync::atomic::AtomicBool;
        let fixture = Fixture::new();
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into()];
        producer.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        producer.command =
            "mkdir -p out/tree/sub && printf a > out/tree/a && printf b > out/tree/sub/b".into();
        let tree = execute(&fixture.cache(), &producer).unwrap().outputs[0].clone();
        let stamps = tree
            .ancestors()
            .nth(3)
            .unwrap()
            .join(tree_stamps::FILE_NAME);
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(true));
        let stop = Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = std::process::Command::new("/bin/true").status();
                    }
                })
            })
            .collect();
        let mut counts = Vec::new();
        for _ in 0..100 {
            fs::write(&stamps, b"BZRSTSTP corrupt").unwrap();
            let walks = tree_walks();
            assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
            counts.push(tree_walks() - walks);
        }
        stop.store(true, Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(false));
        let expected = if cfg!(target_os = "linux") { 2 } else { 1 };
        assert!(counts.iter().all(|&count| count == expected), "{counts:?}");
    }

    #[test]
    fn published_trees_are_read_once_per_process_and_replaced_when_published_again() {
        let fixture = Fixture::new();
        let marker = fixture.0.join("fail");
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into()];
        producer.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        // The marker is not an input: it fails a re-execution with the same key.
        producer.command = format!(
            "test ! -e '{}' && mkdir -p out/tree/sub/empty && printf a > out/tree/a && printf b > out/tree/sub/b",
            marker.display()
        );
        let tree = execute(&fixture.cache(), &producer).unwrap().outputs[0].clone();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        // The publication seeds the memo with exactly what a consumer reads.
        let seeded = memoized_tree(&tree).expect("published tree is memoized");
        let fresh = read_tree(&tree, Some(&root), TreeRead::Published).unwrap();
        assert!(*seeded == fresh);
        assert_eq!(tree_paths(&seeded), tree_paths(&fresh));
        let consumer = |id: &str| {
            let mut consumer = fixture.action();
            consumer.id = id.into();
            // Keyed apart (the id is not keyed, SURVEY3 S1).
            consumer.extra.mnemonic = id.into();
            consumer.inputs = vec![(tree.clone().into(), "in/tree".into())].into();
            consumer.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/tree")]);
            consumer.command =
                "cat in/tree/a in/tree/sub/b > out/result; test -d in/tree/sub/empty".into();
            consumer
        };
        // Consumers stage the memoized tree; nobody walks it again.
        let walks = tree_walks();
        for id in ["first", "second"] {
            let consumed = execute(&fixture.cache(), &consumer(id)).unwrap();
            assert!(!consumed.cache_hit);
            assert_eq!(fs::read(&consumed.outputs[0]).unwrap(), b"ab");
            assert!(execute(&fixture.cache(), &consumer(id)).unwrap().cache_hit);
        }
        assert_eq!(tree_walks(), walks);
        // The memoized value keys a consumer exactly like a fresh read.
        let memo_key = prepare(&consumer("first"), Some(&root)).unwrap().key;
        forget_trees(&tree);
        assert_eq!(
            prepare(&consumer("first"), Some(&root)).unwrap().key,
            memo_key
        );
        assert_eq!(tree_walks(), walks + 1);
        // The producer's cache check always validates the published tree, and
        // the validated value replaces the entry.
        let before = memoized_tree(&tree).unwrap();
        assert!(execute(&fixture.cache(), &producer).unwrap().cache_hit);
        assert_eq!(tree_walks(), walks + 2);
        assert!(!Arc::ptr_eq(&before, &memoized_tree(&tree).unwrap()));
        // A damaged entry whose re-execution fails leaves no memoized tree.
        fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(tree.join("sub/b")).unwrap();
        fs::write(&marker, b"").unwrap();
        assert!(execute(&fixture.cache(), &producer).is_err());
        assert!(memoized_tree(&tree).is_none());
        let Err(error) = prepare(&consumer("first"), Some(&root)) else {
            panic!("a removed tree is not served from the memo");
        };
        assert!(error.contains("cannot inspect"), "{error}");
        // Published again, the new tree replaces it for every consumer.
        fs::remove_file(&marker).unwrap();
        assert!(!execute(&fixture.cache(), &producer).unwrap().cache_hit);
        let republished = memoized_tree(&tree).expect("republished tree is memoized");
        assert!(*republished == read_tree(&tree, Some(&root), TreeRead::Published).unwrap());
        assert!(
            execute(&fixture.cache(), &consumer("first"))
                .unwrap()
                .cache_hit
        );
        let third = execute(&fixture.cache(), &consumer("third")).unwrap();
        assert_eq!(fs::read(&third.outputs[0]).unwrap(), b"ab");
    }

    #[test]
    fn ordered_maps_report_the_first_error_in_item_order() {
        let fail = |&item: &usize| {
            if item % 400 == 399 {
                Err(format!("item {item}"))
            } else {
                Ok(item * 2)
            }
        };
        // Few items: mapped on this thread, up to the first error.
        let small: Vec<usize> = (390..410).collect();
        let results = try_map_ordered(&small, fail);
        assert_eq!(results.len(), 10);
        assert_eq!(results[9], Err("item 399".to_owned()));
        assert!(results[..9].iter().all(Result::is_ok));
        // Many: every item mapped (on several threads), in order.
        let large: Vec<usize> = (0..1000).collect();
        let results = try_map_ordered(&large, fail);
        assert_eq!(results.len(), 1000);
        assert_eq!(results.iter().position(Result::is_err), Some(399));
        assert_eq!(results[998], Ok(1996));
        assert_eq!(results[799], Err("item 799".to_owned()));
        let panicked = std::panic::catch_unwind(|| {
            try_map_ordered(&large, |&item| {
                assert_ne!(item, 700, "intentional panic");
                Ok(item)
            })
        });
        assert!(panicked.is_err());
    }

    /// Concurrent and nested calls take their helpers from one budget: the
    /// threads mapping at any moment never outnumber the calling threads plus
    /// the budget, every helper is given back (also after a panic), and an
    /// exhausted budget maps on the calling thread, sequentially.
    #[test]
    fn ordered_maps_share_one_helper_budget() {
        use std::sync::atomic::AtomicUsize;
        const CAPACITY: usize = 3;
        const CALLERS: usize = 6;
        let budget = HelperBudget::new(CAPACITY);
        let (active, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mappers = Mutex::new(HashSet::new());
        let leaf = |&value: &usize| -> Result<usize, String> {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            mappers.lock().unwrap().insert(std::thread::current().id());
            std::thread::sleep(Duration::from_micros(20));
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(value)
        };
        // Each outer item maps 96 leaves itself (nested, like a tree input
        // read by prepare); unbudgeted, 6 callers would map on up to
        // 6 × 2 × 3 threads at once.
        let inner: Vec<usize> = (0..96).collect();
        let outer = |&chunk: &usize| -> Result<usize, String> {
            let leaves = try_map_ordered_in(&budget, &inner, leaf);
            Ok(chunk + leaves.into_iter().map(Result::unwrap).sum::<usize>())
        };
        let chunks: Vec<usize> = (0..64).collect();
        let callers: HashSet<std::thread::ThreadId> = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(|| {
                        let results = try_map_ordered_in(&budget, &chunks, outer);
                        let expected: Vec<Result<usize, String>> =
                            chunks.iter().map(|chunk| Ok(chunk + 4560)).collect();
                        assert_eq!(results, expected);
                        std::thread::current().id()
                    })
                })
                .collect();
            calls.into_iter().map(|call| call.join().unwrap()).collect()
        });
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak <= CALLERS + CAPACITY, "{peak} threads mapped at once");
        if available_cores() > 2 {
            assert!(
                mappers
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|id| !callers.contains(id)),
                "no helper ever ran"
            );
        }
        assert_eq!(budget.available.load(Ordering::SeqCst), CAPACITY);
        // A panicking item gives its call's helpers back.
        let large: Vec<usize> = (0..1000).collect();
        let panicked = std::panic::catch_unwind(|| {
            try_map_ordered_in(&budget, &large, |&item| {
                assert_ne!(item, 700, "intentional panic");
                Ok(item)
            })
        });
        assert!(panicked.is_err());
        assert_eq!(budget.available.load(Ordering::SeqCst), CAPACITY);
        // Exhausted: everything on the calling thread, up to the first error.
        let none = HelperBudget::new(0);
        let caller = std::thread::current().id();
        let results = try_map_ordered_in(&none, &large, |&item| {
            assert_eq!(std::thread::current().id(), caller);
            if item == 399 {
                Err(format!("item {item}"))
            } else {
                Ok(item)
            }
        });
        assert_eq!(results.len(), 400);
        assert_eq!(results[399], Err("item 399".to_owned()));
        assert_eq!(none.available.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn large_trees_and_input_sets_fail_like_sequential_reads() {
        let fixture = Fixture::new();
        let tree = fixture.0.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        for i in 0..300 {
            fs::write(tree.join(format!("f{i:03}")), format!("{i}")).unwrap();
        }
        fs::write(tree.join("sub/x"), b"x").unwrap();
        let read = read_tree(&tree, None, TreeRead::Input).unwrap();
        assert_eq!(read.files.len(), 301);
        assert_eq!(read.directories, BTreeSet::from([PathBuf::from("sub")]));
        for (name, input) in &read.files {
            let expected = read_regular(&tree.join(name), false, false).unwrap();
            assert!(*input == expected);
            assert_eq!((&input.path, input.size), (&expected.path, expected.size));
        }
        // Inputs: the first failure in input order, wherever it is read.
        let mut action = fixture.action();
        action.inputs = (0..300)
            .map(|i| {
                (
                    tree.join(format!("f{i:03}")).into(),
                    PathBuf::from(format!("in/{i}")).into(),
                )
            })
            .collect();
        action
            .inputs
            .push((tree.join("f001").into(), "in/0".into()));
        action.inputs[100].0 = fixture.0.join("missing").into();
        let Err(error) = prepare(&action, None) else {
            panic!("missing input");
        };
        assert!(error.starts_with("cannot inspect") && error.contains("missing"));
        action.inputs[100].0 = tree.join("f100").into();
        let Err(error) = prepare(&action, None) else {
            panic!("conflicting duplicate");
        };
        assert_eq!(error, "conflicting duplicate input destination 'in/0'");
        action.inputs.pop();
        assert!(prepare(&action, None).is_ok());
        // Trees: a file that cannot be read before a later walk failure.
        symlink("x", tree.join("sub/link")).unwrap();
        if !unsafe_is_root() {
            fs::set_permissions(tree.join("f150"), fs::Permissions::from_mode(0o000)).unwrap();
            // A link is a walk failure of a published tree.
            let Err(error) = read_tree(&tree, None, TreeRead::Published) else {
                panic!("unreadable file");
            };
            assert!(
                error.starts_with(&format!("cannot read '{}'", tree.join("f150").display())),
                "{error}"
            );
            fs::set_permissions(tree.join("f150"), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let Err(error) = read_tree(&tree, None, TreeRead::Published) else {
            panic!("symlink in tree");
        };
        assert!(
            error.starts_with(&format!(
                "published tree artifact entry '{}' is a symlink",
                tree.join("sub/link").display()
            )),
            "{error}"
        );
        // Anywhere else the link is followed.
        let followed = read_tree(&tree, None, TreeRead::Input).unwrap();
        assert_eq!(followed.files.len(), 302);
        assert_eq!(
            followed.files[Path::new("sub/link")].path,
            tree.join("sub/x")
        );
    }

    #[test]
    fn immutable_store_files_are_read_once_per_process() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let read = |path: &Path| {
            let before = FILE_READS.with(std::cell::Cell::get);
            let input = read_input(path, Some(&root), true).unwrap();
            (input, FILE_READS.with(std::cell::Cell::get) - before)
        };
        let create = |path: &Path| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"package x\n").unwrap();
        };
        // Exactly the repository tree stores (registry modules, repository
        // rules, Git sources, the embedded bazel_tools) and blobs.
        for path in [
            root.join("repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/pkg/file.go"),
            root.join("repositories/direct/trees/def0000000000000000000000000000000000000000000000000000000000000/file.go"),
            root.join("repositories/git/trees/0000000000000000000000000000000000000000000000000000000000000111/file.go"),
            root.join("repositories/builtins/trees/0000000000000000000000000000000000000000000000000000000000000222/tools/file.sh"),
            root.join("cas/0123-444"),
        ] {
            create(&path);
            let (first, reads) = read(&path);
            assert_eq!(reads, 1, "{}", path.display());
            let (again, reads) = read(&path);
            assert_eq!(reads, 0, "{}", path.display());
            assert!(again == first);
            assert_eq!((&again.path, again.size), (&path, first.size));
        }
        // Read every time: published outputs, temporary store entries, the
        // working areas of repository rules and module extensions (even a
        // `trees` directory there, e.g. an extension named "trees"), other
        // parts of the repository cache, other spellings and files outside
        // the cache.
        for path in [
            root.join("actions/key/outputs/file"),
            root.join("repositories/trees/.stage-x/file"),
            root.join("repositories/direct/trees/.trash-x/tree/file"),
            root.join("repositories/modextwd/x/file"),
            root.join("repositories/modextwd/trees/x/file"),
            root.join("repositories/direct/stages/slug/file"),
            root.join("repositories/external/+r+n/file"),
            root.join("repositories/downloads/trees/x/file"),
            root.join("repositories/direct/manifests/x/file"),
            root.join("repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/pkg/./file.go"),
            root.join("cas/.tmp-0123-1-2"),
            fixture.0.join("source.go"),
        ] {
            create(&path);
            for _ in 0..2 {
                assert_eq!(read(&path).1, 1, "{}", path.display());
            }
        }
        assert!(!store_file(
            Some(&root),
            &root.join("repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000")
        ));
        assert!(!store_file(None, &root.join("cas/0123-444")));
    }

    /// The byte-level checks of plain paths agree with the component-wise
    /// definitions on every spelling (repeated, trailing and `.`/`..`
    /// components, siblings sharing a prefix, relative paths).
    #[test]
    fn plain_path_checks_agree_with_component_checks() {
        let roots = ["/cache", "/c/root", "/c/ro"];
        let relatives = [
            "",
            "/",
            "/actions",
            "/actions/",
            "/actions/k/outputs/file",
            "/actions/k/outputs/../file",
            "/actions/./k",
            "/actions//k",
            "/actionsx/k",
            "/cas",
            "/cas/0123-444",
            "/cas/.tmp-0123-1-2",
            "/cas/0123-444/",
            "/cas/0123-444/.",
            "/cas/a/b",
            "/repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/pkg/file.go",
            "/repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/pkg/./file.go",
            "/repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000//file.go",
            "/repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/../x/file.go",
            "/repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000",
            "/repositories/trees",
            "/repositories/trees/.stage-x/file",
            "/repositories/direct/trees/def0000000000000000000000000000000000000000000000000000000000000/file.go",
            "/repositories/direct/trees/def0000000000000000000000000000000000000000000000000000000000000",
            "/repositories/direct/trees/.trash-x/tree/file",
            "/repositories/direct/stages/slug/file",
            "/repositories/direct/stages/trees/x/file",
            "/repositories/external/+r+n/file",
            "/repositories/external/trees/x/file",
            "/repositories/git/trees/0000000000000000000000000000000000000000000000000000000000000111/sub/file",
            "/repositories/builtins/trees/0000000000000000000000000000000000000000000000000000000000000222/tools/file.sh",
            "/repositories/builtins/treesx/jkl/file",
            "/repositories/modextwd/x/file",
            "/repositories/modextwd/trees/x/file",
            "/repositories/downloads/trees/x/file",
            "/repositories/treesx/abc/file",
            "/repositories",
            "/work/k/execroot/file",
            "/..",
            "/../cache/cas/x",
            "x/cas/0123-444",
        ];
        for root in roots {
            let root = Path::new(root);
            for relative in relatives {
                let joined = format!("{}{relative}", root.display());
                let others = [
                    joined.clone(),
                    format!("/c{relative}"),
                    relative.trim_start_matches('/').to_owned(),
                ];
                for spelled in others {
                    let path = Path::new(&spelled);
                    let by_components = path.components().collect::<PathBuf>();
                    assert_eq!(
                        plain(path.as_os_str().as_bytes()),
                        path.is_absolute() && by_components.as_os_str() == path.as_os_str(),
                        "plain {spelled}"
                    );
                    assert_eq!(
                        store_file(Some(root), path),
                        store_file_by_components(root, path),
                        "store_file {spelled} below {}",
                        root.display()
                    );
                    assert_eq!(
                        published_output(Some(root), path),
                        published_output_by_components(root, path),
                        "published_output {spelled}"
                    );
                    assert_eq!(
                        owned_by(Some(root), path),
                        path.starts_with(root),
                        "owned_by {spelled}"
                    );
                    assert_eq!(
                        in_actions(root, path),
                        path.starts_with(root.join("actions")),
                        "in_actions {spelled}"
                    );
                    assert_eq!(
                        owned_area(path, root),
                        owned_area_by_components(path, root),
                        "owned area {spelled}"
                    );
                }
            }
        }
    }

    /// The byte comparison of validated relative paths is `Path::cmp`.
    #[test]
    fn relative_destinations_compare_like_paths() {
        let names = [
            "a", "a-b", "a.b", "a/b", "a/b/c", "a/bc", "a0", "ab", "a/b-c", "a/b/c-d", "b", "a/b0",
            "A", "a/B", "a b", "a/\u{e9}", "z/y", "a/b/c/d", "\u{e9}", "a~", "a/~",
        ];
        for a in names {
            assert!(validate_relative(Path::new(a)).is_ok(), "{a}");
            for b in names {
                assert_eq!(
                    compare_relative(a.as_bytes(), b.as_bytes()),
                    Path::new(a).cmp(Path::new(b)),
                    "{a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn cache_owned_directories_are_verified_once_and_links_stay_rejected() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let tree = root.join(
            "repositories/trees/000000000000000000000000000000000000000000000000000000000000000e",
        );
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::write(tree.join("a/b/file"), b"x").unwrap();
        let file = tree.join("a/b/file");
        let walks = full_ancestor_walks();
        for _ in 0..2 {
            assert!(no_linked_ancestor(&file, Some(&root)).unwrap().is_file());
        }
        assert_eq!(full_ancestor_walks(), walks);
        for directory in [
            "repositories",
            "repositories/trees/000000000000000000000000000000000000000000000000000000000000000e/a/b",
        ] {
            assert!(directory_verified(&root.join(directory)), "{directory}");
        }
        // Paths outside the cache take their own memo (source_directories):
        // no full walk, and their directories once per process.
        let source = fixture.0.join("sources/pkg/source");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"x").unwrap();
        let before = full_ancestor_walks();
        for _ in 0..2 {
            assert!(no_linked_ancestor(&source, Some(&root)).unwrap().is_file());
        }
        assert_eq!(full_ancestor_walks(), before);
        assert!(
            source_directories()
                .of(source.parent().unwrap())
                .read()
                .unwrap()
                .contains(source.parent().unwrap())
        );
        // A source below a linked directory fails exactly as before.
        symlink(source.parent().unwrap(), fixture.0.join("sources/linked")).unwrap();
        let linked = fixture.0.join("sources/linked/source");
        assert_eq!(
            no_linked_ancestor(&linked, Some(&root)).unwrap_err(),
            no_linked_ancestor(&linked, None).unwrap_err()
        );
        // Everything else takes the full walk: the execution roots, other
        // spellings, and calls without a cache root.
        let work = root.join("work/x");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("file"), b"x").unwrap();
        for (path, cache) in [
            (work.join("file"), Some(root.as_path())),
            (tree.join("a/./b/file"), Some(root.as_path())),
            (tree.join("a/b/../b/file"), Some(root.as_path())),
            (file.clone(), None),
        ] {
            let before = full_ancestor_walks();
            assert!(no_linked_ancestor(&path, cache).unwrap().is_file());
            assert_eq!(full_ancestor_walks(), before + 1, "{}", path.display());
        }
        assert!(!directory_verified(&work));
        // Links and missing or misspelled entries fail exactly as before.
        symlink(tree.join("a"), tree.join("link")).unwrap();
        symlink(&file, tree.join("a/b/leaf")).unwrap();
        for path in [
            tree.join("link/b/file"),
            tree.join("a/b/leaf"),
            tree.join("a/missing/file"),
            tree.join("a/b/missing"),
            PathBuf::from(format!("{}/", file.display())),
        ] {
            let error = no_linked_ancestor(&path, Some(&root)).unwrap_err();
            assert_eq!(error, no_linked_ancestor(&path, None).unwrap_err());
        }
        assert!(
            no_linked_ancestor(&tree.join("link/b/file"), Some(&root))
                .unwrap_err()
                .contains("symlink is not allowed")
        );
        assert!(!directory_verified(&tree.join("link")));
        // The working areas of repository rules and module extensions are
        // never remembered (not even a `trees` directory there, e.g. of an
        // extension named "trees"): a directory there that becomes a link
        // between two checks is rejected by the second.
        for area in [
            "repositories/modextwd/trees/x",
            "repositories/modextwd/ext",
            "repositories/direct/stages/slug",
            "repositories/external/+r+n",
        ] {
            let directory = root.join(area);
            fs::create_dir_all(directory.join("d")).unwrap();
            fs::write(directory.join("d/file"), b"x").unwrap();
            let before = full_ancestor_walks();
            assert!(
                no_linked_ancestor(&directory.join("d/file"), Some(&root))
                    .unwrap()
                    .is_file()
            );
            assert_eq!(full_ancestor_walks(), before + 1, "{area}");
            assert!(!directory_verified(&directory.join("d")), "{area}");
            fs::rename(directory.join("d"), directory.join("moved")).unwrap();
            symlink(directory.join("moved"), directory.join("d")).unwrap();
            let error = no_linked_ancestor(&directory.join("d/file"), Some(&root)).unwrap_err();
            assert!(error.contains("symlink is not allowed"), "{area}: {error}");
        }
        // Every repository tree store is remembered like the registry's: an
        // edit there is not seen again by this process (its trees are
        // replaced only as a whole, by bazel-rs), only by the next one,
        // whose memo starts empty.
        for store in [
            "repositories/direct/trees/000000000000000000000000000000000000000000000000000000000000000f",
            "repositories/git/trees/000000000000000000000000000000000000000000000000000000000000000f",
            "repositories/builtins/trees/000000000000000000000000000000000000000000000000000000000000000f",
        ] {
            let directory = root.join(store);
            fs::create_dir_all(directory.join("d")).unwrap();
            fs::write(directory.join("d/file"), b"x").unwrap();
            let file = directory.join("d/file");
            let before = full_ancestor_walks();
            assert!(no_linked_ancestor(&file, Some(&root)).unwrap().is_file());
            assert_eq!(full_ancestor_walks(), before, "{store}");
            assert!(directory_verified(&directory.join("d")), "{store}");
            fs::rename(directory.join("d"), directory.join("moved")).unwrap();
            symlink(directory.join("moved"), directory.join("d")).unwrap();
            assert!(no_linked_ancestor(&file, Some(&root)).is_ok(), "{store}");
            for shard in verified_directories().all() {
                shard.write().unwrap().clear();
            }
            assert!(
                no_linked_ancestor(&file, Some(&root))
                    .unwrap_err()
                    .contains("symlink is not allowed"),
                "{store}"
            );
        }
    }

    /// The trusted areas of the cache, exactly: published outputs and blobs
    /// (directories), blobs and the repository tree stores (files).
    #[test]
    fn trusted_cache_areas_are_exactly_the_stores() {
        let root = Path::new("/cache");
        for (relative, owned, stored) in [
            ("actions/k/outputs/file", true, false),
            ("cas/0123-444", true, true),
            ("cas/.tmp-0123-1-2", true, false),
            (
                "repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000/file",
                true,
                true,
            ),
            (
                "repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000",
                true,
                false,
            ),
            (
                "repositories/direct/trees/def0000000000000000000000000000000000000000000000000000000000000/sub/file",
                true,
                true,
            ),
            (
                "repositories/git/trees/0000000000000000000000000000000000000000000000000000000000000111/file",
                true,
                true,
            ),
            (
                "repositories/builtins/trees/0000000000000000000000000000000000000000000000000000000000000222/tools/file.sh",
                true,
                true,
            ),
            ("repositories/trees/.stage-x/file", false, false),
            ("repositories/git/trees/.stage-x/file", false, false),
            ("repositories/direct/trees/.trash-x/tree/file", false, false),
            ("repositories/direct/stages/slug/file", false, false),
            ("repositories/direct/stages/trees/x/file", false, false),
            ("repositories/external/+r+n/file", false, false),
            ("repositories/external/trees/x/file", false, false),
            ("repositories/modextwd/trees/x/file", false, false),
            ("repositories/modextwd/ext/file", false, false),
            ("repositories/downloads/trees/x/file", false, false),
            ("repositories/download_ids/sha256/x", false, false),
            ("repositories/direct/manifests/x.json", false, false),
            ("repositories/locks/x", false, false),
            // A tree's manifest, next to it, and a sibling name beside the
            // trees (a link by canonical name): no trees.
            (
                "repositories/trees/abc0000000000000000000000000000000000000000000000000000000000000.json",
                false,
                false,
            ),
            ("repositories/direct/trees/llvm+/bin/clang", false, false),
            ("repositories/trees/rules_go+/go.mod", false, false),
            ("repositories/trees", false, false),
            ("repositories", false, false),
            ("work/k/execroot/file", false, false),
            ("digests/v2.dmemo", false, false),
        ] {
            let path = root.join(relative);
            assert_eq!(owned_area(&path, root), owned, "owned area {relative}");
            assert_eq!(
                store_file(Some(root), &path),
                stored,
                "store file {relative}"
            );
            let tree = repository_tree_rest(relative.as_bytes());
            assert_eq!(
                tree.is_some(),
                owned && relative.starts_with("repositories/"),
                "{relative}"
            );
        }
    }

    #[test]
    fn param_files_are_written_before_execution_and_keyed_by_content() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.extra.param_files = vec![("out/result-0.params".into(), b"'a b'\n".to_vec())];
        action.command = "cat out/result-0.params > out/result".into();
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), b"'a b'\n");
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.extra.param_files[0].1 = b"changed\n".to_vec();
        let changed = execute(&fixture.cache(), &action).unwrap();
        assert!(!changed.cache_hit);
        assert_eq!(fs::read(&changed.outputs[0]).unwrap(), b"changed\n");
        action
            .extra
            .param_files
            .push(("src/input".into(), Vec::new()));
        assert!(
            validate_structure(&action)
                .unwrap_err()
                .contains("overlaps")
        );
    }

    #[test]
    fn inherited_environment_and_execution_info_are_keyed() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.environment.insert("X".into(), "1".into());
        action.environment.insert("H".into(), "fixed".into());
        action.command =
            "test -z \"${LANG+x}\" && [[ $TMPDIR = /* ]] && printf '%s:%s' \"$X\" \"$H\" > out/result"
                .into();
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), b"1:fixed");
        action
            .extra
            .execution_info
            .insert("no-sandbox".into(), "1".into());
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        // An inherited name the client does not set keeps the fixed value
        // but is keyed (ActionEnvironment.addTo).
        action.extra.inherited_environment.insert("H".into());
        let unset = execute(&fixture.cache(), &action).unwrap();
        assert!(!unset.cache_hit);
        assert_eq!(fs::read(&unset.outputs[0]).unwrap(), b"1:fixed");
        // A resolved client value overrides the fixed one and is keyed
        // (ActionEnvironment.resolve; ActionCacheChecker.computeEffectiveEnvironment).
        action
            .extra
            .client_environment
            .insert("H".into(), "client".into());
        let client = execute(&fixture.cache(), &action).unwrap();
        assert!(!client.cache_hit);
        assert_eq!(fs::read(&client.outputs[0]).unwrap(), b"1:client");
        action
            .extra
            .client_environment
            .insert("H".into(), "other".into());
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        action
            .extra
            .client_environment
            .insert("NOT_INHERITED".into(), "x".into());
        assert_eq!(
            execute(&fixture.cache(), &action).unwrap_err(),
            "client environment value for 'NOT_INHERITED', which is not inherited"
        );
    }

    #[test]
    fn symlink_transform_is_a_real_symlink_to_the_target_and_checks_executable() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command.clear();
        action.extra.transform = Some(Transform::Symlink {
            target: "src/input".into(),
            require_executable: false,
            progress: "Creating symlink out/result".into(),
        });
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), b"hello\n");
        // SymlinkAction.java:221-238: a symlink to the input's absolute path;
        // stat follows it to the target's mode and inode.
        assert!(
            fs::symlink_metadata(&first.outputs[0])
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&first.outputs[0]).unwrap(),
            action.inputs[0].0
        );
        assert_eq!(
            fs::metadata(&first.outputs[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
        assert_eq!(
            fs::metadata(&first.outputs[0]).unwrap().ino(),
            fs::metadata(&action.inputs[0].0).unwrap().ino()
        );
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.extra.transform = Some(Transform::Symlink {
            target: "src/input".into(),
            require_executable: true,
            progress: "Creating symlink out/result".into(),
        });
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(
            error.contains(
                "failed to create symbolic link 'out/result': file 'src/input' is not executable"
            ),
            "{error}"
        );
        fs::set_permissions(&action.inputs[0].0, fs::Permissions::from_mode(0o755)).unwrap();
        let executable = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::metadata(&executable.outputs[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
        action.extra.transform = Some(Transform::Symlink {
            target: "missing".into(),
            require_executable: false,
            progress: "Creating symlink out/result".into(),
        });
        assert!(
            validate_structure(&action)
                .unwrap_err()
                .contains("target must be an input")
        );
    }

    #[test]
    fn template_transform_replaces_sequentially_and_literally() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        fs::write(&action.inputs[0].0, b"A B $x \xff\n").unwrap();
        action.command.clear();
        action.extra.transform = Some(Transform::Template {
            template: "src/input".into(),
            substitutions: vec![
                (b"A".to_vec(), b"AB".to_vec()),
                (b"B".to_vec(), b"C".to_vec()),
                (Vec::new(), b"never".to_vec()),
                (b"$x".to_vec(), b"$y".to_vec()),
            ],
            executable: true,
        });
        let first = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&first.outputs[0]).unwrap(), b"AC C $y \xff\n");
        assert_eq!(mode(&first.outputs[0]), OUTPUT_MODE);
        assert_eq!(replace_all_literal(b"aaa", b"aa", b"b"), b"ba");
        if let Some(Transform::Template { executable, .. }) = action.extra.transform.as_mut() {
            *executable = false;
        }
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        action.extra.transform = Some(Transform::Unsupported {
            message: "explicit gap".into(),
        });
        assert!(
            execute(&fixture.cache(), &action)
                .unwrap_err()
                .contains("explicit gap")
        );
    }

    /// A mapped spawn's key frames its additional artifacts for path
    /// mapping (the `.jdeps` unmapping names their paths), only when it has
    /// some.
    #[test]
    fn mapped_keys_frame_additional_artifacts_for_path_mapping() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.outputs = vec![PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/x.jar")];
        action.extra.mnemonic = "Turbine".into();
        action
            .execution_info
            .insert(crate::path_mapping::REQUIREMENT.into());
        action.extra.path_mapping = Some(Box::new(PathMapping::default()));
        let prepared = |action: &Action| prepare(action, None).unwrap();
        let none = prepared(&action);
        assert!(
            none.mapped,
            "a STRIP Turbine without collisions runs mapped"
        );
        let mut empty = action.clone();
        empty
            .extra
            .path_mapping
            .as_mut()
            .unwrap()
            .additional_artifacts = Vec::new();
        assert_eq!(none.key, prepared(&empty).key);
        let mut one = action.clone();
        one.extra
            .path_mapping
            .as_mut()
            .unwrap()
            .additional_artifacts = vec!["bazel-out/k8-fastbuild/bin/dep/y-hjar.jar".into()];
        let mut moved = action.clone();
        moved
            .extra
            .path_mapping
            .as_mut()
            .unwrap()
            .additional_artifacts =
            vec!["bazel-out/k8-fastbuild-ST-1234/bin/dep/y-hjar.jar".into()];
        let one_key = prepared(&one).key;
        assert_ne!(none.key, one_key);
        assert_ne!(one_key, prepared(&moved).key);
    }

    /// UnresolvedSymlinkAction: one symlink output, no inputs, keyed by the
    /// literal target and its type; it creates the symlink with the
    /// normalized link text, published as is and validated by its text;
    /// consumers stage the literal symlink and key its text; a spawn's
    /// declared symlink output must be a symlink.
    #[test]
    fn unresolved_symlinks_are_created_published_and_staged() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command.clear();
        action.inputs.clear();
        action.extra.transform = Some(Transform::UnresolvedSymlink {
            target: "../x".into(),
            target_type: SymlinkTargetType::Unspecified,
            progress: "Creating symlink out/result".into(),
        });
        assert!(
            validate_structure(&action)
                .unwrap_err()
                .contains("output must be a symlink artifact")
        );
        action.extra.symlink_outputs = action.outputs.iter().cloned().collect();
        validate_structure(&action).unwrap();
        let key = |action: &Action| prepare(action, None).unwrap().key;
        let unspecified = key(&action);
        let mut directory = action.clone();
        directory.extra.transform = Some(Transform::UnresolvedSymlink {
            target: "../x".into(),
            target_type: SymlinkTargetType::Directory,
            progress: String::new(),
        });
        let mut other = action.clone();
        other.extra.transform = Some(Transform::UnresolvedSymlink {
            target: "./a//b/../../../y/".into(),
            target_type: SymlinkTargetType::Unspecified,
            progress: "Creating symlink out/result".into(),
        });
        assert_ne!(unspecified, key(&directory));
        assert_ne!(unspecified, key(&other));
        // Created dangling, published as the symlink itself.
        let first = execute(&fixture.cache(), &action).unwrap();
        assert!(!first.cache_hit);
        assert_eq!(fs::read_link(&first.outputs[0]).unwrap(), Path::new("../x"));
        let again = execute(&fixture.cache(), &action).unwrap();
        assert!(again.cache_hit);
        assert_eq!(again.outputs, first.outputs);
        // A published link with another text is no longer the entry.
        let published = &first.outputs[0];
        fs::remove_file(published).unwrap();
        symlink("../z", published).unwrap();
        assert!(!execute(&fixture.cache(), &action).unwrap().cache_hit);
        assert_eq!(fs::read_link(published).unwrap(), Path::new("../x"));
        // PathFragment.create normalizes the text.
        let normalized = execute(&fixture.cache(), &other).unwrap();
        assert_eq!(
            fs::read_link(&normalized.outputs[0]).unwrap(),
            Path::new("../y")
        );
        // A consumer stages the literal symlink and keys its text.
        let mut consumer = fixture.action();
        consumer.id = "consumer".into();
        consumer.inputs = vec![(first.outputs[0].clone().into(), "pkg/link".into())].into();
        consumer.command = "readlink pkg/link > out/result; test -L pkg/link".into();
        consumer.extra.symlink_inputs = BTreeSet::from([PathBuf::from("pkg/link")]);
        let read = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(fs::read(&read.outputs[0]).unwrap(), b"../x\n");
        let mut retargeted = consumer.clone();
        retargeted.inputs = vec![(normalized.outputs[0].clone().into(), "pkg/link".into())].into();
        assert_ne!(key(&consumer), key(&retargeted));
        let read = execute(&fixture.cache(), &retargeted).unwrap();
        assert_eq!(fs::read(&read.outputs[0]).unwrap(), b"../y\n");
        // A regular file is no unresolved symlink input.
        let mut regular = consumer.clone();
        regular.inputs = vec![(fixture.0.join("source").into(), "pkg/link".into())].into();
        assert!(
            execute(&fixture.cache(), &regular)
                .unwrap_err()
                .contains("is not a symlink")
        );
        // Runfiles transforms reproduce the link text.
        let manifest = Action {
            id: "manifest".into(),
            inputs: vec![(first.outputs[0].clone().into(), "pkg/link".into())].into(),
            outputs: vec!["bin/b.runfiles_manifest".into()],
            extra: ActionExtra {
                transform: Some(Transform::RunfilesManifest {
                    entries: vec![("_main/pkg/link".into(), Some("pkg/link".into()))].into(),
                }),
                symlink_inputs: BTreeSet::from([PathBuf::from("pkg/link")]),
                ..ActionExtra::default()
            },
            ..Action::default()
        };
        let written = execute(&fixture.cache(), &manifest).unwrap();
        assert_eq!(
            fs::read(&written.outputs[0]).unwrap(),
            b"_main/pkg/link ../x\n"
        );
        // A spawn's declared symlink output: created by the process, or
        // `declared output '...' is not a symlink`.
        let mut spawn = fixture.action();
        spawn.id = "spawn".into();
        spawn.command = "ln -s data.txt out/result".into();
        spawn.extra.symlink_outputs = spawn.outputs.iter().cloned().collect();
        let linked = execute(&fixture.cache(), &spawn).unwrap();
        assert_eq!(
            fs::read_link(&linked.outputs[0]).unwrap(),
            Path::new("data.txt")
        );
        spawn.command = "cat src/input > out/result".into();
        // Reported like genuine's checkOutputs (B112).
        let (result, printed) =
            crate::action_console::capture_problems(|| execute(&fixture.cache(), &spawn));
        assert!(
            result
                .unwrap_err()
                .contains("failed: not all outputs were created or valid")
        );
        assert!(
            printed.len() == 1
                && printed[0].ends_with("declared output 'out/result' is not a symlink"),
            "{printed:?}"
        );
    }

    /// PathFragment.create's normalization and the digest of
    /// UnresolvedSymlinkArtifactValue.
    #[test]
    fn unresolved_link_text_and_digest_follow_bazel() {
        for (target, text) in [
            ("data.txt", "data.txt"),
            ("../../../../data.txt", "../../../../data.txt"),
            ("a/./b//c/", "a/b/c"),
            ("a/../b", "b"),
            ("a/../..", ".."),
            ("../a/../b", "../b"),
            ("/../x/./y/..", "/x"),
            ("/", "/"),
            (".", ""),
            ("", ""),
        ] {
            assert_eq!(unresolved_link_text(target), text, "{target}");
        }
        let mut expected: [u8; 32] = Sha256::digest(b"data.txt").into();
        expected[0] ^= 0xff;
        assert_eq!(unresolved_symlink_digest(b"data.txt").0, expected);
    }

    fn ino(path: &Path) -> u64 {
        fs::metadata(path).unwrap().ino()
    }

    fn blob(fixture: &Fixture, content: &[u8], mode: u32) -> PathBuf {
        fixture
            .cache()
            .join(CAS)
            .join(format!("{}-{mode:o}", digest(content)))
    }

    fn link_counts() -> (u64, u64) {
        LINK_COUNTS.with(std::cell::Cell::get)
    }

    #[test]
    fn inputs_are_read_only_hardlinks_to_one_store_inode() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let first = action.inputs[0].0.clone();
        action.inputs.push((first, "other/path.h".into()));
        action.command = stat_command(
            "stat -c '%i %a' src/input other/path.h > out/result; test ! -w src/input || test \"$(id -u)\" = 0",
        );
        let first = execute(&fixture.cache(), &action).unwrap();
        let store = blob(&fixture, b"hello\n", 0o444);
        let expected = format!("{0} 444\n{0} 444\n", ino(&store));
        assert_eq!(fs::read_to_string(&first.outputs[0]).unwrap(), expected);
        assert_eq!(mode(&store), 0o444);
        // Another action stages the same inode; the source is never linked.
        action.id = "second".into();
        let second = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read_to_string(&second.outputs[0]).unwrap(), expected);
        assert_ne!(ino(&store), ino(&action.inputs[0].0));
        assert_eq!(mode(&action.inputs[0].0), 0o644);
        // Executable bits select another blob.
        fs::set_permissions(&action.inputs[0].0, fs::Permissions::from_mode(0o755)).unwrap();
        action.command = stat_command("stat -c '%a' src/input > out/result");
        let executable = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read_to_string(&executable.outputs[0]).unwrap(), "555\n");
        assert!(blob(&fixture, b"hello\n", 0o555).is_file());
    }

    /// Registers `root` in LIVE_SOURCE_ROOTS for one test: its sources are
    /// staged as live links (stage_live_link) when settled.
    #[cfg(target_os = "linux")]
    struct LiveRoot(PathBuf);

    #[cfg(target_os = "linux")]
    impl LiveRoot {
        fn register(root: &Path) -> Self {
            LIVE_SOURCE_ROOTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(root.to_path_buf());
            Self(root.to_path_buf())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for LiveRoot {
        fn drop(&mut self) {
            LIVE_SOURCE_ROOTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|root| *root != self.0);
        }
    }

    /// Moves `path`'s modification time 10 s back: a settled source for
    /// stage_live_link (its change time does not matter there).
    #[cfg(target_os = "linux")]
    fn backdate(path: &Path) {
        let then = SystemTime::now() - Duration::from_secs(10);
        let since = then.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let time = rustix::fs::Timespec {
            tv_sec: i64::try_from(since.as_secs()).unwrap(),
            tv_nsec: i64::from(since.subsec_nanos()),
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &rustix::fs::Timestamps {
                last_access: time,
                last_modification: time,
            },
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    /// B34 (docs/INPUT_MODES.md): a settled source is staged as a link to
    /// the live file, so the process sees its own mode, and no store copy
    /// is made; after the process the source must be unchanged: a change
    /// time alone (`chmod` to the same mode) passes with the keyed content,
    /// a write through the link fails the action (and, as on genuine,
    /// reaches the source). A source modified within the racy margin is
    /// staged as its read-only blob. Linux only: live links are off on macOS
    /// (`local_clock_path`), and the command uses GNU `stat -c`.
    #[cfg(target_os = "linux")]
    #[test]
    fn settled_sources_are_live_links_checked_after_the_process() {
        let fixture = Fixture::new();
        let _live = LiveRoot::register(&fixture.0);
        let mut action = fixture.action();
        let source = action.inputs[0].0.to_path_buf();
        backdate(&source);
        action.command =
            "test -L src/input && stat -L -c %a src/input > out/result && cat src/input >> out/result"
                .into();
        let linked = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::read_to_string(&linked.outputs[0]).unwrap(),
            "644\nhello\n"
        );
        assert!(!blob(&fixture, b"hello\n", 0o444).exists());
        // A change time alone keeps the keyed content.
        action.command = "chmod 644 src/input && cat src/input > out/result".into();
        execute(&fixture.cache(), &action).unwrap();
        // Replaced by other bytes, read, then replaced by a new inode with
        // the keyed bytes again (`git stash` and `pop`): the action read
        // other bytes, so it fails although the path holds the keyed
        // content afterwards.
        let modified = "action 'copy': input dependency src/input was modified during execution.";
        action.command = r#"t=$(readlink src/input) && printf B > "$t.new" && mv "$t.new" "$t" && cat "$t" > out/result && printf 'hello\n' > "$t.new" && mv "$t.new" "$t""#.into();
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(error.contains(modified), "{error}");
        assert_eq!(fs::read(&source).unwrap(), b"hello\n");
        // Any other inode fails, even with the keyed bytes all along.
        backdate(&source);
        action.command =
            r#"t=$(readlink src/input) && cp -p "$t" "$t.new" && mv "$t.new" "$t" && cat "$t" > out/result"#.into();
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(error.contains(modified), "{error}");
        backdate(&source);
        // A write through the link.
        action.command = "printf x >> src/input && cat src/input > out/result".into();
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(
            error.contains(
                "action 'copy': input dependency src/input was modified during execution."
            ),
            "{error}"
        );
        assert_eq!(fs::read(&source).unwrap(), b"hello\nx");
        // Just modified: its blob.
        action.command =
            "test ! -L src/input && stat -c %a src/input > out/result && cat src/input >> out/result"
                .into();
        let blob_staged = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(
            fs::read_to_string(&blob_staged.outputs[0]).unwrap(),
            "444\nhello\nx"
        );
        assert!(blob(&fixture, b"hello\nx", 0o444).is_file());
    }

    /// A reused execution root keeps a live source link (reuse::reconcile:
    /// a symlink whose text is the source's path) and the next action of
    /// the mnemonic sees the same link.
    #[cfg(target_os = "linux")]
    #[test]
    fn reused_roots_keep_live_source_links() {
        let fixture = Fixture::new();
        let _live = LiveRoot::register(&fixture.0);
        let mut action = fixture.action();
        backdate(&action.inputs[0].0);
        action.extra.mnemonic = "Live".into();
        action.execution_info = BTreeSet::from(["no-sandbox".to_owned()]);
        let _scope = StashScope::enter(&fixture.cache());
        let kept = reuse::COUNTS[1].load(Ordering::Relaxed);
        for id in ["first", "second"] {
            action.id = id.into();
            action.command =
                format!("test -L src/input && cat src/input > out/result; echo {id} >> out/result");
            let ran = execute(&fixture.cache(), &action).unwrap();
            assert_eq!(
                fs::read_to_string(&ran.outputs[0]).unwrap(),
                format!("hello\n{id}\n")
            );
        }
        assert!(reuse::COUNTS[1].load(Ordering::Relaxed) > kept);
        drop(_scope);
    }

    /// Staging through open directories, on helpers and into reused roots
    /// (P12) catches what staging caught: an input's link replaced by `mv`
    /// and a file added to a staged directory are not kept for the next
    /// spawn of the root (reuse::reconcile), an in-place `chmod` + write
    /// and a root-style write that puts the mode back fail the spawn as
    /// modified and discard the damaged blob, and the next spawn stages
    /// intact ones.
    #[test]
    fn staging_on_helpers_through_open_directories_catches_changed_inputs() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let mut inputs: Vec<(SharedPath, SharedPath)> = Vec::new();
        for i in 0..24 {
            let path = fixture.0.join(format!("s{i}"));
            fs::write(&path, format!("input {i}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            inputs.push((
                path.into(),
                PathBuf::from(format!("d{}/f{i}", i % 3)).into(),
            ));
        }
        let action = |id: &str, command: &str| Action {
            id: id.into(),
            command: command.into(),
            inputs: inputs.clone().into(),
            outputs: vec![PathBuf::from(format!("out/{id}"))],
            shell_strict: true,
            execution_info: BTreeSet::from(["no-sandbox".to_owned()]),
            extra: ActionExtra {
                mnemonic: "Changed".into(),
                ..ActionExtra::default()
            },
            ..Default::default()
        };
        let read = |result: &ActionResult| fs::read_to_string(&result.outputs[0]).unwrap();
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(Some(8)));
        let before = PARALLEL_STAGINGS.load(Ordering::Relaxed);
        let reused = reuse::COUNTS[0].load(Ordering::Relaxed);
        let scope = StashScope::enter(&cache);
        // An input's link replaced by `mv`, a file added beside another.
        let moved = execute(
            &cache,
            &action(
                "moved",
                "printf other > d0/new && mv d0/new d0/f0 && touch d1/added && cat d0/f0 > out/moved",
            ),
        )
        .unwrap();
        assert_eq!(read(&moved), "other");
        // The next spawn of the root sees the keyed input, not the file.
        let next = execute(
            &cache,
            &action("next", "cat d0/f0 > out/next; ls d1 >> out/next"),
        )
        .unwrap();
        assert_eq!(
            read(&next),
            "input 0\nf1\nf10\nf13\nf16\nf19\nf22\nf4\nf7\n"
        );
        // (Execution-root reuse needs the umask from /proc: Linux only.)
        assert!(reuse::COUNTS[0].load(Ordering::Relaxed) > reused || !cfg!(target_os = "linux"));
        // An in-place write after `chmod`.
        let error = execute(
            &cache,
            &action(
                "written",
                "chmod u+w d2/f2 && printf x >> d2/f2 && cat d2/f2 > out/written",
            ),
        )
        .unwrap_err();
        assert!(
            error.contains("input dependency d2/f2 was modified during execution."),
            "{error}"
        );
        assert!(!blob(&fixture, b"input 2\n", 0o444).exists());
        // A root-style write: the same size, the mode put back (a process
        // running as root needs no write permission).
        let error = execute(
            &cache,
            &action(
                "root",
                "chmod u+w d1/f4 && printf 'input 9\\n' > d1/f4 && chmod 444 d1/f4 && cat d1/f4 > out/root",
            ),
        )
        .unwrap_err();
        assert!(
            error.contains("input dependency d1/f4 was modified during execution."),
            "{error}"
        );
        assert!(!blob(&fixture, b"input 4\n", 0o444).exists());
        let clean = execute(&cache, &action("clean", "cat d1/f4 d2/f2 > out/clean")).unwrap();
        assert_eq!(read(&clean), "input 4\ninput 2\n");
        drop(scope);
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(None));
        if available_cores() > 1 {
            assert!(PARALLEL_STAGINGS.load(Ordering::Relaxed) > before);
        }
    }

    #[test]
    fn in_place_input_modification_fails_and_discards_the_blob() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command =
            "chmod u+w src/input && printf x >> src/input && cat src/input > out/result".into();
        let error = execute(&fixture.cache(), &action).unwrap_err();
        assert!(
            error.contains(
                "action 'copy': input dependency src/input was modified during execution."
            ),
            "{error}"
        );
        assert!(!blob(&fixture, b"hello\n", 0o444).exists());
        assert_eq!(fs::read(&action.inputs[0].0).unwrap(), b"hello\n");
        fixture.assert_unpublished();
        // A writer without chmod is refused by the read-only blob.
        if unsafe_is_root() {
            return;
        }
        action.command = "printf x >> src/input; cat src/input > out/result".into();
        let refused = execute(&fixture.cache(), &action).unwrap_err();
        assert!(
            refused.contains("src/input: Permission denied"),
            "{refused}"
        );
        // The next action stages a fresh, intact blob.
        action.command = "cat src/input > out/result".into();
        let clean = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&clean.outputs[0]).unwrap(), b"hello\n");
        assert!(blob(&fixture, b"hello\n", 0o444).is_file());
    }

    fn unsafe_is_root() -> bool {
        fs::metadata("/proc/self").is_ok_and(|metadata| metadata.uid() == 0)
    }

    #[test]
    fn outputs_are_store_inodes_and_identical_outputs_share_one() {
        let fixture = Fixture::new();
        let mut first = fixture.action();
        first.command = "printf same > out/result".into();
        let mut second = first.clone();
        second.id = "other".into();
        second.outputs = vec!["elsewhere".into()];
        second.command = "printf same > elsewhere".into();
        let a = execute(&fixture.cache(), &first).unwrap();
        let b = execute(&fixture.cache(), &second).unwrap();
        let store = blob(&fixture, b"same", 0o555);
        assert_eq!(ino(&a.outputs[0]), ino(&store));
        assert_eq!(ino(&b.outputs[0]), ino(&store));
        assert_eq!(mode(&a.outputs[0]), OUTPUT_MODE);
        // A consumer stages the producer's inode.
        let mut consumer = fixture.action();
        consumer.id = "consumer".into();
        consumer.inputs = vec![(a.outputs[0].clone().into(), "generated".into())].into();
        consumer.command = stat_command("stat -c %i generated > out/result");
        let consumed = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(
            fs::read_to_string(&consumed.outputs[0]).unwrap(),
            format!("{}\n", ino(&store))
        );
        // Tampering with a published output (and so its blob) is detected.
        fs::set_permissions(&a.outputs[0], fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&a.outputs[0], b"evil").unwrap();
        fs::set_permissions(&a.outputs[0], fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!execute(&fixture.cache(), &first).unwrap().cache_hit);
        assert_eq!(fs::read(&a.outputs[0]).unwrap(), b"same");
        assert_eq!(fs::read(blob(&fixture, b"same", 0o555)).unwrap(), b"same");
        assert!(!execute(&fixture.cache(), &second).unwrap().cache_hit);
    }

    /// Distinct artifacts with one content are distinct inodes inside an
    /// action (Bazel links each input to its own file); one artifact at
    /// several paths is one inode. The further artifacts are staged from
    /// persistent distinct copies of the blob, reused by later actions and
    /// replaced when damaged, like blobs.
    #[test]
    fn distinct_artifacts_with_one_content_are_staged_as_distinct_inodes() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        let first = action.inputs[0].0.clone();
        let second = fixture.0.join("second");
        let third = fixture.0.join("third");
        fs::write(&second, b"hello\n").unwrap();
        fs::write(&third, b"hello\n").unwrap();
        action.inputs = vec![
            (first.clone(), "a".into()),
            (first, "again/a".into()),
            (second.into(), "b".into()),
            (third.into(), "c".into()),
        ]
        .into();
        action.command = stat_command("stat -L -c %i a again/a b c > out/result");
        let result = execute(&fixture.cache(), &action).unwrap();
        let text = fs::read_to_string(&result.outputs[0]).unwrap();
        let inodes: Vec<&str> = text.lines().collect();
        let store = blob(&fixture, b"hello\n", 0o444);
        let copy = |n: usize| PathBuf::from(format!("{}.{n}", store.display()));
        assert_eq!(
            inodes,
            [ino(&store), ino(&store), ino(&copy(1)), ino(&copy(2))].map(|inode| inode.to_string())
        );
        assert_eq!(mode(&copy(2)), 0o444);
        // Another action reuses the copies.
        let (one, two) = (ino(&copy(1)), ino(&copy(2)));
        action.id = "again".into();
        action.command.push_str("; true");
        execute(&fixture.cache(), &action).unwrap();
        assert_eq!((ino(&copy(1)), ino(&copy(2))), (one, two));
        // A damaged copy is replaced.
        fs::set_permissions(copy(1), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(copy(1), b"evil!!").unwrap();
        fs::set_permissions(copy(1), fs::Permissions::from_mode(0o444)).unwrap();
        action.id = "third".into();
        action.command.push_str("; cat b >> out/result");
        let result = execute(&fixture.cache(), &action).unwrap();
        assert!(
            fs::read_to_string(&result.outputs[0])
                .unwrap()
                .ends_with("\nhello\n")
        );
        assert_eq!(fs::read(copy(1)).unwrap(), b"hello\n");
    }

    /// A large staging runs on helper threads (run_file_jobs) and gives the
    /// execution root exactly what a sequential staging gives: the same
    /// files at the same paths with the same inodes — one per distinct
    /// artifact, the distinct copies' ordinals decided in the inputs'
    /// order, one artifact one inode at all its paths — in a fresh root
    /// and in a reused one.
    #[test]
    fn large_stagings_on_helpers_place_what_a_sequential_staging_places() {
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let mut inputs: Vec<(SharedPath, SharedPath)> = Vec::new();
        for i in 0..48 {
            let path = fixture.0.join(format!("s{i}"));
            // Every third file has the same content.
            let content = if i % 3 == 0 {
                "same\n".to_owned()
            } else {
                format!("file {i}\n")
            };
            fs::write(&path, content).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let path: SharedPath = path.into();
            inputs.push((
                path.clone(),
                PathBuf::from(format!("d{}/e{}/f{i}", i % 4, i % 7)).into(),
            ));
            if i % 5 == 0 {
                inputs.push((path, PathBuf::from(format!("alias/f{i}")).into()));
            }
        }
        let names: Vec<String> = inputs
            .iter()
            .map(|(_, name)| name.display().to_string())
            .collect();
        let action = |id: &str| Action {
            id: id.into(),
            command: stat_command(&format!(
                "for f in {names}; do printf '%s ' \"$f\"; stat -L -c '%i %a' \"$f\"; done > out/{id}; cat {names} >> out/{id}",
                names = names.join(" ")
            )),
            inputs: inputs.clone().into(),
            outputs: vec![PathBuf::from(format!("out/{id}"))],
            shell_strict: true,
            execution_info: BTreeSet::from(["no-sandbox".to_owned()]),
            extra: ActionExtra {
                mnemonic: "Parallel".into(),
                ..ActionExtra::default()
            },
            ..Default::default()
        };
        let run = |id: &str| -> String {
            fs::read_to_string(&execute(&cache, &action(id)).unwrap().outputs[0]).unwrap()
        };
        let sequential = run("sequential");
        // Each inode once per distinct artifact: the 16 equal sources are
        // 16 inodes, an alias has its source's.
        let inode = |name: &str| -> String {
            sequential
                .lines()
                .find(|line| line.starts_with(&format!("{name} ")))
                .unwrap()
                .split(' ')
                .nth(1)
                .unwrap()
                .to_owned()
        };
        let equal: BTreeSet<String> = (0..48)
            .step_by(3)
            .map(|i| inode(&format!("d{}/e{}/f{i}", i % 4, i % 7)))
            .collect();
        assert_eq!(equal.len(), 16, "{sequential}");
        assert_eq!(inode("alias/f15"), inode("d3/e1/f15"));
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(Some(8)));
        let before = PARALLEL_STAGINGS.load(Ordering::Relaxed);
        let parallel = run("parallel");
        let scope = StashScope::enter(&cache);
        let reused_before = reuse::COUNTS[0].load(Ordering::Relaxed);
        let first = run("first");
        let reused = run("reused");
        let reused_after = reuse::COUNTS[0].load(Ordering::Relaxed);
        drop(scope);
        STAGING_FILES_PER_THREAD_TEST.with(|hook| hook.set(None));
        assert_eq!(parallel, sequential);
        assert_eq!(first, sequential);
        assert_eq!(reused, sequential);
        // (Execution-root reuse needs the umask from /proc: Linux only.)
        assert!(reused_after > reused_before || !cfg!(target_os = "linux"));
        // (Helpers are taken from the process-wide budget, which other
        // tests share: at least one of the three ran on helpers.)
        if available_cores() > 1 {
            assert!(PARALLEL_STAGINGS.load(Ordering::Relaxed) > before);
        }
    }

    #[test]
    fn an_output_hardlinked_to_another_file_gets_its_own_inode() {
        // bazel_lib's copy_to_directory hardlinks its inputs into its output
        // tree; an input staged as a link to a repository tree file then
        // shared the tree file's inode, which publication made 0555 and
        // linked into the store (OpenROAD: libcxx's default_assertion_handler.in).
        let fixture = Fixture::new();
        let outside = fixture.0.join("tree-file");
        fs::write(&outside, b"tree\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o444)).unwrap();
        let mut action = fixture.action();
        action.command = format!("ln {} out/result", outside.display());
        let result = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&result.outputs[0]).unwrap(), b"tree\n");
        let metadata = fs::metadata(&outside).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o444);
        assert_eq!(metadata.nlink(), 1);
        assert_ne!(ino(&result.outputs[0]), metadata.ino());
    }

    #[test]
    fn failed_hardlinks_fall_back_to_copies() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command =
            stat_command("stat -c %i src/input > out/result; cat src/input >> out/result");
        FORCE_LINK_ERRNO.with(|force| force.set(18));
        LINK_COUNTS.with(|counts| counts.set((0, 0)));
        let result = execute(&fixture.cache(), &action);
        FORCE_LINK_ERRNO.with(|force| force.set(0));
        let result = result.unwrap();
        let text = fs::read_to_string(&result.outputs[0]).unwrap();
        let store = blob(&fixture, b"hello\n", 0o444);
        assert!(text.ends_with("\nhello\n"), "{text}");
        assert_ne!(text, format!("{}\nhello\n", ino(&store)));
        // One staged copy; the output is published by rename.
        assert_eq!(link_counts(), (1, 1));
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn symlink_outputs_and_their_targets_are_one_inode_for_consumers() {
        let fixture = Fixture::new();
        let header = fixture.0.join("hdr.h");
        fs::write(&header, b"#pragma once\n").unwrap();
        fs::set_permissions(&header, fs::Permissions::from_mode(0o644)).unwrap();
        let mut link = fixture.action();
        link.id = "virtual".into();
        link.command.clear();
        link.inputs = vec![(header.clone().into(), "pkg/hdr.h".into())].into();
        link.outputs = vec!["pkg/_virtual_includes/hdr.h".into()];
        link.extra.transform = Some(Transform::Symlink {
            target: "pkg/hdr.h".into(),
            require_executable: false,
            progress: "Creating symlink".into(),
        });
        let linked = execute(&fixture.cache(), &link).unwrap();
        assert_eq!(fs::read_link(&linked.outputs[0]).unwrap(), header);
        // Symlink of a symlink: a chain, like Bazel.
        let mut chain = link.clone();
        chain.id = "chain".into();
        chain.inputs = vec![(
            linked.outputs[0].clone().into(),
            "pkg/_virtual_includes/hdr.h".into(),
        )]
        .into();
        chain.outputs = vec!["pkg/again.h".into()];
        chain.extra.transform = Some(Transform::Symlink {
            target: "pkg/_virtual_includes/hdr.h".into(),
            require_executable: false,
            progress: "Creating symlink".into(),
        });
        let chained = execute(&fixture.cache(), &chain).unwrap();
        assert_eq!(
            fs::read_link(&chained.outputs[0]).unwrap(),
            linked.outputs[0]
        );
        let mut consumer = fixture.action();
        consumer.id = "compile".into();
        consumer.inputs = vec![
            (header.clone().into(), "pkg/hdr.h".into()),
            (
                linked.outputs[0].clone().into(),
                "pkg/_virtual_includes/hdr.h".into(),
            ),
            (chained.outputs[0].clone().into(), "pkg/again.h".into()),
        ]
        .into();
        consumer.command = stat_command(
            "stat -L -c %i pkg/hdr.h pkg/_virtual_includes/hdr.h pkg/again.h | sort -u | wc -l > out/result",
        );
        let compiled = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(
            fs::read_to_string(&compiled.outputs[0]).unwrap().trim(),
            "1"
        );
        // Retargeting a published symlink is detected on the next use.
        fs::remove_file(&linked.outputs[0]).unwrap();
        symlink(&consumer.inputs[2].0, &linked.outputs[0]).unwrap();
        let rebuilt = execute(&fixture.cache(), &link).unwrap();
        assert!(!rebuilt.cache_hit);
        assert_eq!(fs::read_link(&rebuilt.outputs[0]).unwrap(), header);
        // A changed target invalidates the old entry's validity.
        fs::write(&header, b"#pragma twice\n").unwrap();
        let mut stale = link.clone();
        stale.inputs = vec![(header.clone().into(), "pkg/hdr.h".into())].into();
        assert!(!execute(&fixture.cache(), &stale).unwrap().cache_hit);
        // Other symlinks stay rejected as inputs.
        let outside = fixture.0.join("outside-link");
        symlink(&header, &outside).unwrap();
        consumer.inputs = vec![(outside.into(), "pkg/hdr.h".into())].into();
        assert!(
            execute(&fixture.cache(), &consumer)
                .unwrap_err()
                .contains("symlink is not allowed")
        );
    }

    /// A process's File executable that is a generated alias of a
    /// repository tree's file (an actions.symlink output: rules_python's
    /// interpreter executable) is staged as a symlink to that file, so a
    /// program resolving its own path (CPython's prefix search; here
    /// `readlink -f "$0"`) finds its installation in the tree; so is the
    /// file at its own execution path (`external/<repo>/...`) and as a
    /// runfile, every input of a repository tree. Writing through the link
    /// fails the action like any modified input, and the tree's file is
    /// never removed as a damaged blob.
    #[test]
    fn generated_executables_aliasing_tree_files_resolve_into_the_tree() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let tree = root.join("repositories/direct/trees/abc0000000000000000000000000000000000000000000000000000000000000");
        fs::create_dir_all(tree.join("lib")).unwrap();
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::write(tree.join("lib/landmark"), b"in the tree\n").unwrap();
        let tool = tree.join("bin/tool");
        let writer = tree.join("bin/writer");
        write_executable_script(
            &tool,
            "#!/bin/sh\nhome=$(dirname \"$(dirname \"$(readlink -f \"$0\")\")\")\ncat \"$home/lib/landmark\" > out/result\n",
            0o755,
        );
        write_executable_script(
            &writer,
            "#!/bin/sh\nprintf x >> \"$0\"\ntouch out/result\n",
            0o755,
        );
        let alias = |source: &Path, name: &str| alias_output(&fixture, source, name);
        let run = |id: &str, source: PathBuf, program: &str| {
            run_executable(&fixture, id, source, program)
        };
        let ran = run("alias", alias(&tool, "tool"), "bazel-out/bin/tools/tool").unwrap();
        assert_eq!(fs::read(&ran.outputs[0]).unwrap(), b"in the tree\n");
        for (id, program) in [
            ("direct", "external/repo/bin/tool"),
            ("runfile", "bazel-out/bin/x.runfiles/repo/bin/tool"),
        ] {
            let ran = run(id, tool.clone(), program).unwrap();
            assert_eq!(fs::read(&ran.outputs[0]).unwrap(), b"in the tree\n", "{id}");
        }
        // As a plain input too, not only as the process's executable.
        let mut action = fixture.action();
        action.id = "input".into();
        action.command = "sh external/repo/bin/tool".into();
        action.inputs = vec![(tool.clone().into(), "external/repo/bin/tool".into())].into();
        let ran = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&ran.outputs[0]).unwrap(), b"in the tree\n");
        let wrote = run(
            "writer",
            alias(&writer, "writer"),
            "bazel-out/bin/tools/writer",
        )
        .unwrap_err();
        assert!(
            wrote.contains(
                "input dependency bazel-out/bin/tools/writer was modified during execution."
            ),
            "{wrote}"
        );
        assert!(writer.is_file());
    }

    /// The published output of an actions.symlink action
    /// `bazel-out/bin/tools/<name>` aliasing `source` (its input at
    /// `external/repo/bin/<name>`), as rules_python's interpreter executable
    /// aliases the interpreter.
    fn alias_output(fixture: &Fixture, source: &Path, name: &str) -> PathBuf {
        let mut link = fixture.action();
        link.id = format!("alias-{name}");
        link.command.clear();
        link.inputs = vec![(
            source.to_path_buf().into(),
            format!("external/repo/bin/{name}").into(),
        )]
        .into();
        link.outputs = vec![format!("bazel-out/bin/tools/{name}").into()];
        link.extra.transform = Some(Transform::Symlink {
            target: format!("external/repo/bin/{name}").into(),
            require_executable: true,
            progress: "Creating symlink".into(),
        });
        execute(&fixture.cache(), &link).unwrap().outputs[0].clone()
    }

    /// Run `source`, staged at the execution path `program`, as the
    /// process's File executable.
    fn run_executable(
        fixture: &Fixture,
        id: &str,
        source: PathBuf,
        program: &str,
    ) -> Result<ActionResult, String> {
        let mut action = fixture.action();
        action.id = id.into();
        // Keyed apart (the id is not keyed, SURVEY3 S1).
        action.extra.mnemonic = id.into();
        action.command.clear();
        action.program = Some(program.into());
        action.executable_file = true;
        action.inputs = vec![(source.into(), program.into())].into();
        execute(&fixture.cache(), &action)
    }

    /// Rewrite `path` in place with `contents` (from offset 0, no
    /// truncation: the same inode), without this process holding a
    /// writable descriptor to it (see write_executable_script: ETXTBSY).
    fn rewrite_in_place(path: &Path, contents: &str) {
        let status = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" 1<>"$1""#, "rewrite-in-place"])
            .arg(path)
            .arg(contents)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "cannot rewrite {}", path.display());
    }

    /// The file memo keeps a repository tree file's digest by its path for
    /// the whole process, so a tree file rewritten in place after a first
    /// action read it — same inode, size and mode, even its modification
    /// time restored — still has its old digest in the next action's key.
    /// Blob staging then stages the blob of those keyed bytes; a link into
    /// the tree (stage_tree_link) would run the new ones and publish their
    /// result under the old key, so the link is verified by content when it
    /// is staged.
    #[test]
    fn tree_links_verify_the_keyed_content_when_staged() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let tool = root.join("repositories/direct/trees/abc0000000000000000000000000000000000000000000000000000000000000/bin/tool");
        fs::create_dir_all(tool.parent().unwrap()).unwrap();
        write_executable_script(&tool, "#!/bin/sh\necho AAAA > out/result\n", 0o755);
        // Settled, so that the first read also enters the per-process digest
        // memo (by the birth-time key of a cache-owned file).
        let settled = SystemTime::now() - Duration::from_secs(60);
        File::open(&tool).unwrap().set_modified(settled).unwrap();
        let alias = alias_output(&fixture, &tool, "tool");
        let first = run_executable(&fixture, "first", alias.clone(), "bazel-out/bin/tools/tool");
        assert_eq!(fs::read(&first.unwrap().outputs[0]).unwrap(), b"AAAA\n");
        rewrite_in_place(&tool, "#!/bin/sh\necho BBBB > out/result\n");
        File::open(&tool).unwrap().set_modified(settled).unwrap();
        let error = run_executable(&fixture, "second", alias, "bazel-out/bin/tools/tool")
            .map(|second| fs::read_to_string(&second.outputs[0]).unwrap())
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "input '{}' changed while it was being staged",
                tool.display()
            )
        );
    }

    /// After the process, a link into a repository tree is judged by the
    /// tree's file (the link itself is the process's own): another inode
    /// renamed over that path, or its removal, fails the action like an
    /// in-place write, unless the path holds a file with the keyed content
    /// and mode (a republication of the same tree identity replaces every
    /// inode by identical bytes and modes).
    /// A file another process hardlinks while it is read (rules_oci's
    /// copy_to_directory over a pulled layout in two configurations: its
    /// change time moves, its bytes do not) is read again; a size change
    /// is not retried, and a same-size rewrite that restored the mtime is
    /// read again and gives the new bytes' digest, never the old one.
    #[test]
    fn linked_files_are_read_again_when_only_their_change_time_moved() {
        let fixture = Fixture::new();
        let dir = fixture.0.join("linked");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("blob");
        fs::write(&file, b"layer bytes").unwrap();
        let hook = |action: Box<dyn FnMut(&Path)>| {
            READ_HOOK.with(|hook| *hook.borrow_mut() = Some(action));
        };
        let link_once = |file: &Path| -> Box<dyn FnMut(&Path)> {
            let mut done = false;
            let other = file.with_file_name("other-link");
            Box::new(move |path: &Path| {
                if !done {
                    done = true;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    fs::hard_link(path, &other).unwrap();
                    fs::remove_file(&other).unwrap();
                }
            })
        };
        // Without the retry the read fails.
        hook(link_once(&file));
        let error =
            hash_file_from(&file, fs::symlink_metadata(&file).unwrap(), false, false).unwrap_err();
        assert!(error.ends_with(CHANGED_WHILE_READ), "{error}");
        hook(link_once(&file));
        let (found, _) = hash_linked_file(&file, fs::symlink_metadata(&file).unwrap()).unwrap();
        assert_eq!(found, digest(b"layer bytes"));
        // Grown during the read: no second read.
        hook(Box::new(|path: &Path| {
            let mut handle = OpenOptions::new().append(true).open(path).unwrap();
            handle.write_all(b"!").unwrap();
        }));
        let error = hash_linked_file(&file, fs::symlink_metadata(&file).unwrap()).unwrap_err();
        assert!(error.ends_with(CHANGED_WHILE_READ), "{error}");
        // The same size, the mtime restored: read again, the new bytes.
        fs::write(&file, b"layer bytes").unwrap();
        let mut done = false;
        hook(Box::new(move |path: &Path| {
            if !done {
                done = true;
                std::thread::sleep(std::time::Duration::from_millis(20));
                let mtime = fs::symlink_metadata(path).unwrap().modified().unwrap();
                fs::write(path, b"other bytes").unwrap();
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            }
        }));
        let (found, _) = hash_linked_file(&file, fs::symlink_metadata(&file).unwrap()).unwrap();
        assert_eq!(found, digest(b"other bytes"));
        READ_HOOK.with(|hook| *hook.borrow_mut() = None);
    }

    #[test]
    fn tree_links_count_replaced_tree_files_as_modified_unless_identical() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let bin = root.join("repositories/direct/trees/abc0000000000000000000000000000000000000000000000000000000000000/bin");
        fs::create_dir_all(&bin).unwrap();
        // Each script finds its tree file through the link.
        for (name, body) in [
            // Different bytes renamed over it.
            (
                "renamer",
                r#"cp "$t" "$t.new" && printf x >> "$t.new" && mv "$t.new" "$t""#,
            ),
            // The same bytes, another mode.
            (
                "moder",
                r#"cp "$t" "$t.new" && chmod 644 "$t.new" && mv "$t.new" "$t""#,
            ),
            // The same bytes and mode, as another inode.
            ("copier", r#"cp -p "$t" "$t.new" && mv "$t.new" "$t""#),
            ("remover", r#"rm "$t""#),
        ] {
            write_executable_script(
                &bin.join(name),
                format!("#!/bin/sh\nt=$(readlink -f \"$0\")\n{body} && touch out/result\n"),
                0o755,
            );
        }
        let run = |name: &str| {
            let alias = alias_output(&fixture, &bin.join(name), name);
            run_executable(
                &fixture,
                name,
                alias,
                &format!("bazel-out/bin/tools/{name}"),
            )
        };
        let modified = |name: &str| {
            format!(
                "action '{name}': input dependency bazel-out/bin/tools/{name} was modified during execution."
            )
        };
        assert_eq!(run("renamer").map(|_| ()), Err(modified("renamer")));
        assert_eq!(fs::read(bin.join("renamer")).unwrap().last(), Some(&b'x'));
        assert_eq!(run("moder").map(|_| ()), Err(modified("moder")));
        run("copier").unwrap();
        assert_eq!(run("remover").map(|_| ()), Err(modified("remover")));
    }

    /// Only an alias of a repository tree's file runs through a link into
    /// the store: an alias of a workspace source, of a published regular
    /// output or of a file in a repository rule's working area keeps blob
    /// staging, a regular file that resolves to itself in the execution
    /// root.
    #[test]
    fn aliases_of_sources_and_outputs_keep_blob_staging() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let probe = "#!/bin/sh\nif [ -L \"$0\" ]; then echo link; else echo file; fi > out/result\nreadlink -f \"$0\" >> out/result\n";
        let source = fixture.0.join("workspace/bin/tool");
        let stage = root.join("repositories/direct/stages/slug/bin/tool");
        for path in [&source, &stage] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_executable_script(path, probe, 0o755);
        }
        let mut generate = fixture.write_action(probe.as_bytes().to_vec());
        generate.outputs = vec!["bazel-out/bin/gen/tool".into()];
        generate.write.as_mut().unwrap().executable = true;
        let output = execute(&fixture.cache(), &generate).unwrap().outputs[0].clone();
        assert!(fs::symlink_metadata(&output).unwrap().is_file());
        for (name, target) in [("source", source), ("output", output), ("stage", stage)] {
            let alias = alias_output(&fixture, &target, name);
            assert_eq!(fs::read_link(&alias).unwrap(), target, "{name}");
            let program = format!("bazel-out/bin/tools/{name}");
            let ran = run_executable(&fixture, name, alias, &program).unwrap();
            let result = fs::read_to_string(&ran.outputs[0]).unwrap();
            let (kind, resolved) = result.split_once('\n').unwrap();
            assert_eq!(kind, "file", "{name}");
            assert!(
                resolved.ends_with(&format!("/execroot/{program}\n")),
                "{name}: {resolved}"
            );
        }
    }

    /// A read-only file of a repository tree (rules_python's interpreter
    /// `lib/` after `chmod -R ugo-w`: 0444, the blob's own mode) is staged
    /// as a link to it (stage_tree_link) and never hardlinked into the
    /// store (ensure_blob copies such a file): the direct repository store
    /// rejects a tree file with a second link, so a linked blob made the
    /// interpreter's repository re-execute on the next command and republish
    /// over its read-only tree. A published output is still linked.
    #[test]
    fn read_only_repository_files_are_copied_into_the_store_never_linked() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let module = root.join("repositories/direct/trees/abc0000000000000000000000000000000000000000000000000000000000000/lib/python3.12/os.py");
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::write(&module, b"# stdlib\n").unwrap();
        fs::set_permissions(&module, fs::Permissions::from_mode(0o444)).unwrap();
        let mut action = fixture.action();
        action.inputs = vec![(module.clone().into(), "src/input".into())].into();
        let executed = execute(&fixture.cache(), &action).unwrap();
        assert_eq!(fs::read(&executed.outputs[0]).unwrap(), b"# stdlib\n");
        assert_eq!(fs::metadata(&module).unwrap().nlink(), 1);
        // The published output (0555, cache-owned) shares its blob's inode.
        assert!(fs::metadata(&executed.outputs[0]).unwrap().nlink() >= 2);
    }

    /// A published symlink output whose target lies in a repository tree
    /// store (an external repository's header or directory, as
    /// `_virtual_includes` links have): consumers read the target through
    /// the link, its store file once per process. A target in a repository
    /// rule's working area is read and checked on every use.
    #[test]
    fn symlink_outputs_into_store_trees_are_followed_and_memoized() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.cache()).unwrap();
        let root = fs::canonicalize(fixture.cache()).unwrap();
        let create = |path: &Path, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        };
        let tree = root.join("repositories/git/trees/abc0000000000000000000000000000000000000000000000000000000000000");
        let header = tree.join("pkg/hdr.h");
        create(&header, "store\n");
        create(&tree.join("dir/a"), "a");
        create(&tree.join("dir/sub/b"), "b");
        let symlink_to = |id: &str, source: &Path, target: &str| {
            let mut link = fixture.action();
            link.id = id.into();
            link.command.clear();
            link.inputs = vec![(source.to_path_buf().into(), target.into())].into();
            link.outputs = vec![format!("out/{id}").into()];
            link.extra.transform = Some(Transform::Symlink {
                target: target.into(),
                require_executable: false,
                progress: "Creating symlink".into(),
            });
            link
        };
        let file_link = symlink_to("file-link", &header, "pkg/hdr.h");
        let linked = execute(&fixture.cache(), &file_link).unwrap();
        assert_eq!(fs::read_link(&linked.outputs[0]).unwrap(), header);
        let mut tree_link = symlink_to("tree-link", &tree.join("dir"), "in/dir");
        tree_link.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/dir")]);
        tree_link.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree-link")]);
        let tree_linked = execute(&fixture.cache(), &tree_link).unwrap();
        assert_eq!(
            fs::read_link(&tree_linked.outputs[0]).unwrap(),
            tree.join("dir")
        );
        assert_eq!(
            tree_linked.trees[&0],
            [PathBuf::from("a"), PathBuf::from("sub/b")]
        );
        let mut consumer = fixture.action();
        consumer.id = "consumer".into();
        consumer.inputs = vec![
            (linked.outputs[0].clone().into(), "x/hdr.h".into()),
            (tree_linked.outputs[0].clone().into(), "x/dir".into()),
        ]
        .into();
        consumer.extra.tree_inputs = BTreeSet::from([PathBuf::from("x/dir")]);
        consumer.command = "cat x/hdr.h x/dir/a x/dir/sub/b > out/result".into();
        let consumed = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(fs::read(&consumed.outputs[0]).unwrap(), b"store\nab");
        // The link is a published output, its target a store file, which
        // this process already read: following the link reads nothing.
        assert!(!store_file(Some(&root), &linked.outputs[0]));
        assert!(store_file(Some(&root), &header));
        let reads = FILE_READS.with(std::cell::Cell::get);
        let input = read_input(&linked.outputs[0], Some(&root), true).unwrap();
        assert_eq!((input.path.as_path(), input.size), (header.as_path(), 6));
        assert_eq!(FILE_READS.with(std::cell::Cell::get), reads);
        assert!(execute(&fixture.cache(), &file_link).unwrap().cache_hit);
        assert!(execute(&fixture.cache(), &consumer).unwrap().cache_hit);
        // The same link into a repository rule's working area: its target
        // is read again on every use, through the full ancestor walk.
        let stage = root.join("repositories/direct/stages/slug/pkg/hdr.h");
        create(&stage, "stage\n");
        let staged = execute(
            &fixture.cache(),
            &symlink_to("stage-link", &stage, "pkg/hdr.h"),
        )
        .unwrap();
        assert_eq!(fs::read_link(&staged.outputs[0]).unwrap(), stage);
        for _ in 0..2 {
            let (reads, walks) = (FILE_READS.with(std::cell::Cell::get), full_ancestor_walks());
            let input = read_input(&staged.outputs[0], Some(&root), true).unwrap();
            assert_eq!(input.path, stage);
            assert_eq!(FILE_READS.with(std::cell::Cell::get), reads + 1);
            assert_eq!(full_ancestor_walks(), walks + 1);
        }
    }

    #[test]
    fn tree_outputs_are_store_inodes_and_tree_symlinks_are_real_symlinks() {
        let fixture = Fixture::new();
        let mut producer = fixture.action();
        producer.inputs.clear();
        producer.outputs = vec!["out/tree".into()];
        producer.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/tree")]);
        producer.command =
            "mkdir out/tree/sub && printf same > out/tree/a && printf same > out/tree/sub/b".into();
        let tree = execute(&fixture.cache(), &producer).unwrap();
        let store = blob(&fixture, b"same", 0o555);
        assert_eq!(ino(&tree.outputs[0].join("a")), ino(&store));
        assert_eq!(ino(&tree.outputs[0].join("sub/b")), ino(&store));
        let mut link = fixture.action();
        link.id = "tree-link".into();
        link.command.clear();
        link.inputs = vec![(tree.outputs[0].clone().into(), "in/tree".into())].into();
        link.extra.tree_inputs = BTreeSet::from([PathBuf::from("in/tree")]);
        link.outputs = vec!["out/link".into()];
        link.extra.tree_outputs = BTreeSet::from([PathBuf::from("out/link")]);
        link.extra.transform = Some(Transform::Symlink {
            target: "in/tree".into(),
            require_executable: false,
            progress: "Creating symlink".into(),
        });
        let linked = execute(&fixture.cache(), &link).unwrap();
        assert!(
            fs::symlink_metadata(&linked.outputs[0])
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&linked.outputs[0]).unwrap(), tree.outputs[0]);
        assert_eq!(
            linked.trees[&0],
            [PathBuf::from("a"), PathBuf::from("sub/b")]
        );
        let hit = execute(&fixture.cache(), &link).unwrap();
        assert!(hit.cache_hit);
        assert_eq!(hit.trees, linked.trees);
        let mut consumer = fixture.action();
        consumer.id = "tree-consumer".into();
        consumer.inputs = vec![(linked.outputs[0].clone().into(), "t".into())].into();
        consumer.extra.tree_inputs = BTreeSet::from([PathBuf::from("t")]);
        consumer.command =
            stat_command("cat t/a t/sub/b > out/result; stat -c %i t/a >> out/result");
        let consumed = execute(&fixture.cache(), &consumer).unwrap();
        assert_eq!(
            fs::read_to_string(&consumed.outputs[0]).unwrap(),
            format!("samesame{}\n", ino(&store))
        );
    }

    /// The per-process digest memo remembers a state it read only when the
    /// state was settled — by its modification and change time, for an
    /// owned file by its modification and birth time (an old modification
    /// time alone settles nothing) — and then for every path of the inode;
    /// what this process produced it remembers by that path alone, until it
    /// removes or replaces the file there.
    #[test]
    fn digest_memo_remembers_settled_states_and_produced_paths() {
        let fixture = Fixture::new();
        let path = fixture.0.join("fresh");
        fs::write(&path, b"fresh").unwrap();
        let (value, metadata) = hash_file(&path, false, false).unwrap();
        assert_eq!(value, digest(b"fresh"));
        // Just written: a same-size rewrite could keep the timestamps.
        assert_eq!(memoized(&path, &file_key(&metadata, false)), None);
        // An output being published is never remembered by its path.
        let (_, metadata) = hash_file(&path, true, true).unwrap();
        assert_eq!(memoized(&path, &file_key(&metadata, true)), None);
        let old = SystemTime::now() - Duration::from_secs(60);
        let later = SystemTime::now() + crate::digest_memo::RACY_MARGIN + Duration::from_secs(1);
        assert!(!settled(&fs::metadata(&path).unwrap(), old, false));
        assert!(settled(&fs::metadata(&path).unwrap(), later, false));
        assert!(settled(&fs::metadata(&path).unwrap(), later, true));
        // An old mtime with a fresh ctime and birth time (a `touch -d`, an
        // extracted archive, `cp -p`): racy for every file.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert!(!settled(&metadata, SystemTime::now(), true));
        assert!(!settled(&metadata, SystemTime::now(), false));
        let (_, metadata) = hash_file(&path, true, false).unwrap();
        assert_eq!(memoized(&path, &file_key(&metadata, true)), None);
        // A settled file (this crate's manifest): remembered for every path
        // of its inode, by its kind of key only.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let (value, metadata) = hash_file(&manifest, false, false).unwrap();
        let key = file_key(&metadata, false);
        assert_eq!(memoized(&manifest, &key), Some((value, true)));
        assert_eq!(
            memoized(&fixture.0.join("a-link"), &key),
            Some((value, true))
        );
        assert_eq!(memoized(&manifest, &file_key(&metadata, true)), None);
        // Produced: by its path only, until it is forgotten.
        let blob = fixture.0.join("blob");
        fs::write(&blob, b"blob").unwrap();
        let metadata = fs::metadata(&blob).unwrap();
        let key = file_key(&metadata, true);
        remember_owned(&blob, &metadata, digest(b"blob"), None);
        assert_eq!(memoized(&blob, &key), Some((digest(b"blob"), false)));
        assert_eq!(memoized(&fixture.0.join("blob-link"), &key), None);
        forget_produced(&blob);
        assert_eq!(memoized(&blob, &key), None);
        // A published output below its action entry, until the entry goes.
        let entry = fixture.0.join("entry");
        let output = entry.join("outputs/out");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::hard_link(&blob, &output).unwrap();
        remember_owned(&output, &metadata, digest(b"blob"), Some(&entry));
        assert_eq!(memoized(&output, &key), Some((digest(b"blob"), false)));
        forget_published(&entry);
        assert_eq!(memoized(&output, &key), None);
    }

    /// The build event file's digests (crate::bep): a published output's
    /// link in the output tree is known by its entry's path while it is the
    /// inode this process produced there; another file with the same bytes
    /// and size is not, nor is anything once the entry is forgotten.
    #[test]
    fn known_file_digests_follow_the_entry_inode() {
        let fixture = Fixture::new();
        let entry = fixture.0.join("known-entry");
        let output = entry.join("outputs/out");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, b"known").unwrap();
        let metadata = fs::metadata(&output).unwrap();
        remember_owned(&output, &metadata, digest(b"known"), Some(&entry));
        let tree = fixture.0.join("execroot-out");
        fs::hard_link(&output, &tree).unwrap();
        let linked = fs::metadata(&tree).unwrap();
        assert_eq!(
            known_file_digest(&tree, &linked, Some(&output)),
            Some(digest(b"known").0)
        );
        assert_eq!(known_file_digest(&tree, &linked, None), None);
        let copy = fixture.0.join("execroot-copy");
        fs::write(&copy, b"known").unwrap();
        let copied = fs::metadata(&copy).unwrap();
        assert_eq!(known_file_digest(&copy, &copied, Some(&output)), None);
        assert_eq!(
            known_file_digest(
                &fixture.0,
                &fs::metadata(&fixture.0).unwrap(),
                Some(&output)
            ),
            None
        );
        forget_published(&entry);
        assert_eq!(known_file_digest(&tree, &linked, Some(&output)), None);
    }

    /// A file's digest is never served for another file: a file that is
    /// read, then deleted and replaced (at another path) by a file of the
    /// same size inside the same timestamp tick usually gets the deleted
    /// file's inode number and identical timestamps, birth time included
    /// (always on this overlayfs), so a memo keyed by the inode's stat alone
    /// answers for it. Covered: an execution-root output read for
    /// publication, a cache-owned file with an old (`touch -d`)
    /// modification time, and the replacement read as a file outside the
    /// cache (change-time key) after a cache-owned (birth-time key) read.
    /// Before the fix: about 1,800 of 1,800 inode numbers reused and
    /// thousands of stale digests.
    #[test]
    fn a_new_file_never_inherits_a_deleted_files_digest() {
        let fixture = Fixture::new();
        let old = SystemTime::now() - Duration::from_secs(60);
        // (owned, publishing)
        let reads: [(bool, bool); 3] = [(true, true), (true, false), (false, false)];
        let (mut reused, mut stale) = (0, Vec::new());
        for round in 0..300 {
            for (variant, &(owned, publishing)) in reads.iter().enumerate() {
                for old_mtime in [false, true] {
                    let write = |path: &Path, bytes: &[u8]| {
                        write_file(path, bytes, 0).unwrap();
                        if old_mtime {
                            File::options()
                                .write(true)
                                .open(path)
                                .unwrap()
                                .set_modified(old)
                                .unwrap();
                        }
                        set_mode(path, OUTPUT_MODE).unwrap();
                    };
                    let name = format!("{round}-{variant}-{old_mtime}");
                    let deleted = fixture.0.join(format!("deleted-{name}"));
                    write(&deleted, b"dupdupdu");
                    // (The previous round's files were deleted as well.)
                    if read_regular(&deleted, owned, publishing).unwrap().digest
                        != digest(b"dupdupdu")
                    {
                        stale.push(format!("{name}: first read"));
                    }
                    let inode = ino(&deleted);
                    fs::remove_file(&deleted).unwrap();
                    let new = fixture.0.join(format!("new-{name}"));
                    write(&new, b"u0000001");
                    reused += usize::from(ino(&new) == inode);
                    for (owned, publishing) in reads {
                        let found = read_regular(&new, owned, publishing).unwrap().digest;
                        if found != digest(b"u0000001") {
                            stale.push(format!(
                                "{name}: read as owned={owned} publishing={publishing}"
                            ));
                        }
                    }
                    fs::remove_file(&new).unwrap();
                }
            }
        }
        eprintln!("inode numbers reused: {reused} of {}", 300 * 3 * 2);
        assert!(
            stale.is_empty(),
            "{} stale digests (inode numbers reused {reused} times), first: {:?}",
            stale.len(),
            &stale[..stale.len().min(5)]
        );
    }

    /// The executor's path: write actions run one after another, outputs of
    /// one size alternating between a content whose blob already exists
    /// (its execution-root file is not linked into the store and goes away
    /// with the execution root) and a new one. Every published output has
    /// its own action's bytes, and a second process (fresh memos) finds
    /// every entry valid.
    #[test]
    fn outputs_of_one_size_are_published_with_their_own_content() {
        let fixture = Fixture::new();
        let content = |index: usize| {
            if index.is_multiple_of(2) {
                b"dupdupdu".to_vec()
            } else {
                format!("u{index:07}").into_bytes()
            }
        };
        let mut wrong = Vec::new();
        for index in 0..600 {
            let mut action = fixture.write_action(content(index));
            action.id = format!("write-{index}");
            action.outputs = vec![format!("out/f{index:05}").into()];
            let result = execute(&fixture.cache(), &action).unwrap();
            let published = fs::read(&result.outputs[0]).unwrap();
            if published != content(index) {
                wrong.push((index, String::from_utf8_lossy(&published).into_owned()));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} outputs published with another action's bytes, first: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(5)]
        );
    }

    /// No digest of a file this process did not observe reaches the
    /// persistent memo: a file outside the cache (a source being saved)
    /// that reuses the inode number of an execution-root output read for
    /// publication and removed with its execution root, in the same
    /// timestamp tick, is read for its own bytes and — racy — not recorded.
    /// Before the fix, the stale per-process answer was recorded (trusted)
    /// for the new file and the next process read it from the table (1,862
    /// of 2,000 such files in a scratch run against 0363050).
    #[test]
    fn stale_states_never_reach_the_persistent_table() {
        use crate::digest_memo::{Key, Table};
        let fixture = Fixture::new();
        let cache = fixture.cache();
        let work = cache.join("work/x");
        let outside = fixture.0.join("outside");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let table: &'static Table = Box::leak(Box::new(Table::new(&cache)));
        TEST_TABLE.with(|cell| cell.set(Some(table)));
        let mut wrong = Vec::new();
        for round in 0..500 {
            let deleted = work.join(format!("a{round}"));
            write_file(&deleted, b"dupdupdu", 0).unwrap();
            set_mode(&deleted, OUTPUT_MODE).unwrap();
            read_regular(&deleted, true, true).unwrap();
            fs::remove_file(&deleted).unwrap();
            let new = outside.join(format!("b{round}"));
            write_file(&new, b"u0000001", 0).unwrap();
            if read_regular(&new, false, false).unwrap().digest != digest(b"u0000001") {
                wrong.push(round);
            }
        }
        // A settled file read and hashed: a record that makes the table
        // worth saving (trusted records only ride along). No other test of
        // this process reads it.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
        read_regular(&manifest, false, false).unwrap();
        TEST_TABLE.with(|cell| cell.set(None));
        assert!(matches!(
            table.save(),
            Ok(crate::digest_memo::Saved::Written { .. })
        ));
        let reloaded = Table::new(&cache);
        let recorded = (0..500)
            .filter(|round| {
                let path = outside.join(format!("b{round}"));
                let key = Key::of(&fs::symlink_metadata(&path).unwrap(), false).unwrap();
                reloaded.lookup(&path, &key).is_some()
            })
            .count();
        assert!(wrong.is_empty(), "stale digests in rounds {wrong:?}");
        assert_eq!(recorded, 0, "racy files were recorded");
        let key = Key::of(&fs::symlink_metadata(&manifest).unwrap(), false).unwrap();
        assert!(reloaded.lookup(&manifest, &key).is_some());
    }

    /// A process an action leaves behind in its group (here a background
    /// `sleep`) is killed once the action's process exits, like Bazel's
    /// process-wrapper does: it could otherwise still change the outputs
    /// after they were hashed and published.
    #[test]
    fn processes_an_action_leaves_behind_are_killed() {
        #[cfg(not(target_os = "linux"))]
        let alive = |pid: &str| crate::platform::test_process_alive(pid.parse().unwrap());
        #[cfg(target_os = "linux")]
        let alive = |pid: &str| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let (_, rest) = stat.rsplit_once(')')?;
                    rest.trim_start().chars().next()
                })
                .is_some_and(|state| !matches!(state, 'Z' | 'X'))
        };
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command = "sleep 60 & echo $! > out/result".into();
        let result = execute(&fixture.cache(), &action).unwrap();
        let pid = fs::read_to_string(&result.outputs[0]).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty());
        // The SIGKILLed process still has to run its exit; on a loaded host
        // that can take a while. 20 s is far below the 60 s it would sleep.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let killed = loop {
            if !alive(pid) {
                break true;
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if !killed {
            let _ = Command::new("kill").args(["-9", pid]).status();
        }
        assert!(killed, "background process {pid} outlived its action");
    }

    #[test]
    fn emlink_hardlink_failures_fall_back_to_copies() {
        // EMLINK: the blob reached the filesystem's link-count limit.
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command =
            stat_command("stat -c %i src/input > out/result; cat src/input >> out/result");
        FORCE_LINK_ERRNO.with(|force| force.set(31));
        LINK_COUNTS.with(|counts| counts.set((0, 0)));
        let result = execute(&fixture.cache(), &action);
        FORCE_LINK_ERRNO.with(|force| force.set(0));
        let result = result.unwrap();
        let text = fs::read_to_string(&result.outputs[0]).unwrap();
        let store = blob(&fixture, b"hello\n", 0o444);
        assert!(text.ends_with("\nhello\n"), "{text}");
        assert_ne!(text, format!("{}\nhello\n", ino(&store)));
        assert_eq!(fs::read(&store).unwrap(), b"hello\n");
        assert_eq!(link_counts(), (1, 1));
        assert!(execute(&fixture.cache(), &action).unwrap().cache_hit);
    }

    #[test]
    fn a_blob_removed_before_linking_is_ensured_again() {
        let fixture = Fixture::new();
        let mut action = fixture.action();
        action.command =
            stat_command("stat -c %i src/input > out/result; cat src/input >> out/result");
        REMOVE_BLOB_BEFORE_LINK.with(|hook| hook.set(true));
        let result = execute(&fixture.cache(), &action);
        REMOVE_BLOB_BEFORE_LINK.with(|hook| hook.set(false));
        let result = result.unwrap();
        let store = blob(&fixture, b"hello\n", 0o444);
        assert_eq!(
            fs::read_to_string(&result.outputs[0]).unwrap(),
            format!("{}\nhello\n", ino(&store))
        );
    }

    /// `validate_structure_with` accepts exactly what `validate_structure`
    /// accepts once the shared paths are listed, or declines (the caller
    /// then validates the full listing): never accepts an action the full
    /// validation rejects.
    #[test]
    fn shared_namespace_validation_agrees_with_the_full_one() {
        let shared: Vec<&str> = vec![
            "external/py/bin/python3",
            "external/py/lib/os.py",
            "external/py/lib/json/__init__.py",
            "external/py/lib/json/decoder.py",
        ];
        let check = |shared: &[&str], own: &[&str], outputs: &[&str], trees: &[&str]| {
            let path = |index: usize| shared[index].as_bytes();
            let namespace = InputNamespace::of(shared.len(), &path);
            let pair = |path: &&str| {
                let path: SharedPath = PathBuf::from(path).into();
                (path.clone(), path)
            };
            let action = Action {
                id: "//p:x#0".into(),
                program: Some("external/py/bin/python3".into()),
                inputs: own.iter().map(pair).collect(),
                outputs: outputs.iter().map(PathBuf::from).collect(),
                extra: ActionExtra {
                    tree_inputs: trees.iter().map(PathBuf::from).collect(),
                    ..ActionExtra::default()
                },
                ..Action::default()
            };
            let with = validate_structure_with(
                &action,
                &SharedPaths {
                    namespace: &namespace,
                    path: &path,
                },
            );
            let mut full = action.clone();
            full.inputs.extend(shared.iter().map(pair));
            let full = validate_structure(&full).is_ok();
            assert!(!with || full, "accepted what the full validation rejects");
            (with, full)
        };
        let out = ["bazel-out/bin/p/x.pyc"];
        // A plain spawn: its source, an interpreter listed twice.
        assert_eq!(
            check(&shared, &["p/x.py", "external/py/bin/python3"], &out, &[]),
            (true, true)
        );
        // An output at a shared path, below one, above one.
        for output in [
            "external/py/lib/os.py",
            "external/py/lib/os.py/x",
            "external/py/lib",
        ] {
            assert_eq!(check(&shared, &["p/x.py"], &[output], &[]), (false, false));
        }
        // An own input above or below a shared one.
        for own in ["external/py/lib/json", "external/py/lib/os.py/x"] {
            assert_eq!(check(&shared, &[own], &out, &[]), (false, false));
        }
        // A shared run that overlaps itself, or holds an unsafe path.
        let overlapping = ["external/py/lib", "external/py/lib/os.py"];
        assert_eq!(check(&overlapping, &["p/x.py"], &out, &[]), (false, false));
        let unsafe_path = ["external/py/../x"];
        assert_eq!(check(&unsafe_path, &["p/x.py"], &out, &[]), (false, false));
        // A tree input among the shared paths, or listed nowhere.
        assert_eq!(
            check(&shared, &["p/x.py"], &out, &["external/py/lib/os.py"]),
            (true, true)
        );
        assert_eq!(
            check(&shared, &["p/x.py"], &out, &["p/tree"]),
            (false, false)
        );
    }
}
