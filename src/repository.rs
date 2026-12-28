//! Lazy repository roots and strict apparent-name resolution.
//!
//! Main-repository source operations never evaluate MODULE.bazel. External
//! resolution records the graph once; generated import aliases are metadata-only.
//! Ordinary groups prepare on generated-root/mapping demand, while repository
//! rules execute only on root demand. Local source roots remain
//! live inputs; archive sources are materialized only when requested. Git sources
//! are materialized for discovery and revalidated before repository use.
use crate::label::{Label, PackageId, validate_repository_name};
use crate::module_graph::{self, ModuleSource, ResolvedGraph, ResolverOptions};
use crate::patch_inputs::LocalPatchPlan;
use crate::registry::Registry;
use crate::repository_catalog::{self, DirectCatalog};
use crate::repository_demand::DemandSlot;
use crate::{custom_rule::AttrValue, loading, repository_rule};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// [`RepositorySet::shared_mapping`]'s copy of a mapping table entry.
type SharedMapping = Arc<BTreeMap<String, String>>;

/// The canonical root list of [`RepositorySet::link_policy`]
/// ([`RepositorySet::link_others`]) and the roots (name, path) it was made
/// of: those canonicalized (`names`) and those whose canonical form failed
/// (retried), `visited` roots in all at the latest visit applied.
#[derive(Debug, Default)]
struct LinkOthers {
    names: crate::fast_hash::FxHashMap<String, Vec<PathBuf>>,
    failed: Vec<(String, PathBuf)>,
    visited: usize,
    others: Arc<crate::source_links::RootList>,
}

impl LinkOthers {
    fn holds(&self, name: &str, root: &Path) -> bool {
        self.names
            .get(name)
            .is_some_and(|roots| roots.iter().any(|known| known == root))
    }
}

/// The canonical form of a root, the repository store or a blocked prefix
/// as the link policy and the recorded-input keys take it (W6R): not
/// recorded where taken — [`RepositorySet::record_link_anchors`] records
/// them once at the end of planning — unless the `canon` hook is off (a
/// test's kill switch).
pub(crate) fn link_canonical_form(path: &Path) -> std::io::Result<PathBuf> {
    if crate::observed_fs::hook(crate::observed_fs::Hook::Canon) {
        // snapshot-unrecorded: recorded once at the end of planning for every counting root, the store and the blocked prefixes (RepositorySet::record_link_anchors, W6R)
        std::fs::canonicalize(path)
    } else {
        crate::observed_fs::canonicalize(path)
    }
}

/// Demanding `@@bazel_tools` without the built-in profile. Its mapping entry
/// exists in every module, like Bazel; only its contents are absent.
pub(crate) const BAZEL_TOOLS_UNAVAILABLE: &str = "the built-in repository @@bazel_tools is visible to every module but has no contents in the explicit-module profile; drop --experimental-builtin-modules=false";

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The direct and extension-generated repositories whose roots the
    /// load unit evaluating on this no-demand thread (a loading worker)
    /// obtained before the sequential engine had them ([`UnitRoots`]).
    static UNIT_ROOTS: std::cell::RefCell<Option<BTreeSet<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Records, while it lives, the direct and extension-generated
/// repositories whose roots a load unit obtains on a worker before the
/// sequential engine has them — published by the worker's own warm-reuse
/// probe or by another worker's, demanded by the package or by a `.bzl`
/// module its loads reach, also at a hit of a memo whose miss demands
/// them (the shared `.bzl` cache, the ignored subdirectories:
/// [`RepositorySet::note_obtained`]; W6 review F2 and its follow-ups).
/// They count as materialized for order-dependent decisions only once
/// the coordinator commits the unit
/// ([`RepositorySet::note_committed_roots`]): the sequential engine
/// demands them at that load. A warm-reuse probe records in a nested
/// scope ([`Self::during`]): what it obtained is stored with the root it
/// publishes and counts wherever that root does.
pub(crate) struct UnitRoots {
    previous: Option<Option<BTreeSet<String>>>,
}

impl UnitRoots {
    pub(crate) fn record() -> Self {
        let previous = UNIT_ROOTS.with(|roots| roots.replace(Some(BTreeSet::new())));
        Self {
            previous: Some(previous),
        }
    }

    /// Run `probe` in its own scope: its result and what it obtained on
    /// this thread — the roots it obtained (a warm-reuse probe's
    /// recorded-input check demands the roots its inputs name), which the
    /// enclosing scope does not see, and what it observed for the
    /// analysis snapshot, in a detached capture (W6R): both are stored
    /// with the root it publishes and count where that root does
    /// ([`DirectRuntime::mark_sequential`]).
    fn during<R>(probe: impl FnOnce() -> R) -> (R, crate::repository_demand::Obtained) {
        let scope = Self::record();
        let (result, observations) = crate::observed_fs::capture_detached(probe);
        (
            result,
            crate::repository_demand::Obtained {
                keys: scope.finish(),
                observations,
            },
        )
    }

    /// The recorded repositories, in name order.
    pub(crate) fn finish(mut self) -> Vec<String> {
        let previous = self.previous.take().flatten();
        UNIT_ROOTS
            .with(|roots| roots.replace(previous))
            .map(|roots| roots.into_iter().collect())
            .unwrap_or_default()
    }

    /// Note `canonical`'s root, just obtained on this thread, unless the
    /// sequential engine already has it.
    fn note<T>(canonical: &str, slot: &DemandSlot<T>) {
        if !crate::repository_demand::no_demand_active() || slot.sequential().is_some() {
            return;
        }
        UNIT_ROOTS.with(|roots| {
            if let Some(roots) = roots.borrow_mut().as_mut()
                && !roots.contains(canonical)
            {
                // The groups a speculation published it on (cold-p7,
                // `count_root`): committed with the unit's own groups,
                // before the roots and where the unit's output is written.
                let mut lifted = false;
                for key in slot.obtained() {
                    if key.starts_with(EVAL_GROUP_KEY) {
                        roots.insert(key.clone());
                        lifted = true;
                    }
                }
                // On an extension's speculative preparation: its commit
                // commits those groups before it writes its output, so a
                // write held already (preceding them in the walk's order)
                // makes the outcome unusable, as for a group it adopts
                // itself (`adopt_speculated_group`).
                if lifted && crate::extension_speculation::active() {
                    ADOPTED.with(|adopted| adopted.borrow_mut().1 |= crate::ui::deferred_pending());
                }
                roots.insert(canonical.to_owned());
            }
        });
    }
}

impl Drop for UnitRoots {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            UNIT_ROOTS.with(|roots| *roots.borrow_mut() = previous);
        }
    }
}

thread_local! {
    /// The extension groups whose finished speculative preparation the
    /// evaluator's pool load on this thread used ([`EvalAdoption`]), in
    /// first-use order; `None`: not such a load.
    static EVAL_GROUPS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
    /// The groups the load on this thread counts itself in flight for
    /// ([`GroupFlight`]): released when the load ends ([`EvalAdoption`]).
    static EVAL_FLIGHT: std::cell::RefCell<Vec<(String, Arc<std::sync::Mutex<GroupFlight>>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The only groups the load on this thread may adopt (`None`: any;
    /// [`EvalAdoption::start_limited`]).
    static EVAL_ALLOWED: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// The evaluator's pool loads adopting a group's speculative preparation
/// right now, per group, and the groups whose speculative preparation was
/// dropped (prepared otherwise where the walk prepares them): a load
/// adopting a dropped group, or one still in flight when its group is
/// dropped (what it loads may enter the shared caches after their
/// eviction), is the internal error ([`EVAL_ADOPTION_MISMATCH`]).
#[derive(Debug, Default)]
pub(crate) struct GroupFlight {
    inflight: BTreeMap<String, usize>,
    dropped: BTreeSet<String>,
}

/// The load on this thread ended: its groups are no longer in flight.
fn release_eval_flight(flight: Vec<(String, Arc<std::sync::Mutex<GroupFlight>>)>) {
    for (id, groups) in flight {
        let mut groups = lock_ignoring_poison(&groups);
        if let Some(count) = groups.inflight.get_mut(&id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                groups.inflight.remove(&id);
            }
        }
    }
}

/// The key of an extension group a pool load used speculatively, among a
/// node's obtained roots (docs/EVALUATOR.md "Extensions on the pool"):
/// [`RepositorySet::note_committed_roots`] prepares the group there — the
/// speculation's commit, where the sequential engine's load prepares it —
/// before it notes the roots (some are the group's repositories). Sorts
/// before every repository name.
pub(crate) const EVAL_GROUP_KEY: &str = "\u{1}prepare:ordinary:";

/// `BAZEL_RS_EVAL_AHEAD_DEBUG`: what the evaluator's pool and the
/// speculations ahead of the sequential pass decide (cold-eval P4a/P4b), on
/// stderr (`1`) or appended to the file it names.
pub(crate) fn ahead_debug(message: impl FnOnce() -> String) {
    // `1`: stderr; anything else: a file the lines are appended to.
    static ON: std::sync::LazyLock<Option<std::ffi::OsString>> = std::sync::LazyLock::new(|| {
        // snapshot-unrecorded: a diagnostics switch; it changes nothing the build computes.
        std::env::var_os("BAZEL_RS_EVAL_AHEAD_DEBUG")
    });
    // Milliseconds since the first line (correlates the lines with each
    // other and, with BAZEL_RS_EVAL_TIMELINE, with the timeline's marks).
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    let stamp = || {
        let process = START.elapsed().as_millis();
        match crate::eval_timeline::elapsed() {
            Some(phase1) => format!("[{process} ms, phase 1 +{} ms]", phase1.as_millis()),
            None => format!("[{process} ms]"),
        }
    };
    match ON.as_deref() {
        None => {}
        Some(value) if value == "1" => eprintln!("bazel-rs: ahead: {} {}", stamp(), message()),
        Some(_) => {
            use std::io::Write as _;
            // Opened once; each line one write (lines of concurrent threads
            // never interleave, and the log costs no open per line: it
            // shifted the very races it traces).
            static FILE: std::sync::LazyLock<Option<std::fs::File>> =
                std::sync::LazyLock::new(|| {
                    // snapshot-unrecorded: a diagnostics log written, never read.
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(ON.as_deref()?)
                        .ok()
                });
            if let Some(mut file) = FILE.as_ref() {
                let line = format!("bazel-rs: ahead: {} {}\n", stamp(), message());
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}

/// While it lives, a no-demand package load of the evaluator's pool on
/// this thread may use the finished speculative preparation of an
/// extension group the coordinator has not prepared yet
/// ([`RepositorySet::eval_adopt_group`]) instead of stopping at the
/// group's sentinel; [`Self::finish`] lists the groups it used, which the
/// load's commit prepares first (the speculation's commit, verified there).
pub(crate) struct EvalAdoption {
    previous: Option<Option<Vec<String>>>,
    previous_flight: Vec<(String, Arc<std::sync::Mutex<GroupFlight>>)>,
    previous_allowed: Option<Vec<String>>,
}

impl EvalAdoption {
    pub(crate) fn start() -> Self {
        Self::start_with(None)
    }

    /// [`Self::start`] for a lookup in a package a pool load adopted the
    /// groups `allowed` for (their ids, as [`Self::finish`] lists them):
    /// only those (committed where the tape replays that load, before the
    /// lookup's user reads the package), never another.
    pub(crate) fn start_limited(allowed: &[String]) -> Self {
        let ids = allowed
            .iter()
            .map(|key| key.strip_prefix(EVAL_GROUP_KEY).unwrap_or(key).to_owned())
            .collect();
        Self::start_with(Some(ids))
    }

    fn start_with(allowed: Option<Vec<String>>) -> Self {
        let previous = EVAL_GROUPS.with(|groups| groups.replace(Some(Vec::new())));
        let previous_flight = EVAL_FLIGHT.with(|flight| std::mem::take(&mut *flight.borrow_mut()));
        let previous_allowed = EVAL_ALLOWED.with(|limit| limit.replace(allowed));
        Self {
            previous: Some(previous),
            previous_flight,
            previous_allowed,
        }
    }

    /// The groups the load used, as [`EVAL_GROUP_KEY`] keys in first-use
    /// order.
    pub(crate) fn finish(mut self) -> Vec<String> {
        let previous = self.previous.take().flatten();
        self.end_flight();
        EVAL_GROUPS
            .with(|groups| groups.replace(previous))
            .unwrap_or_default()
            .into_iter()
            .map(|id| format!("{EVAL_GROUP_KEY}{id}"))
            .collect()
    }

    /// The load ends (finished or abandoned): its groups' flight released.
    fn end_flight(&mut self) {
        let previous = std::mem::take(&mut self.previous_flight);
        let flight = EVAL_FLIGHT.with(|flight| flight.replace(previous));
        release_eval_flight(flight);
        let allowed = self.previous_allowed.take();
        EVAL_ALLOWED.with(|limit| *limit.borrow_mut() = allowed);
    }
}

impl Drop for EvalAdoption {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            self.end_flight();
            EVAL_GROUPS.with(|groups| *groups.borrow_mut() = previous);
        }
    }
}

thread_local! {
    /// A local repository rule executes speculatively on this thread for
    /// the evaluator's pool ([`RepositorySet::eval_local_blocker`]): its
    /// `execute()` aborts the speculation.
    static EVAL_LOCAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a local repository rule executes speculatively on this thread
/// (crate::repository_ctx refuses its `execute()`: a subprocess may write
/// anything, which only the rule's sequential execution may do).
pub(crate) fn eval_local_speculation() -> bool {
    EVAL_LOCAL.with(std::cell::Cell::get)
}

/// Restores [`EVAL_LOCAL`].
struct EvalLocalGuard(bool);

impl Drop for EvalLocalGuard {
    fn drop(&mut self) {
        EVAL_LOCAL.with(|local| local.set(self.0));
    }
}

/// Whether a pool load on this thread may use speculative preparations
/// ([`EvalAdoption`]).
fn eval_adopting() -> bool {
    EVAL_GROUPS.with(|groups| groups.borrow().is_some())
}

/// Note a group the pool load on this thread used.
fn note_eval_group(id: &str) {
    EVAL_GROUPS.with(|groups| {
        if let Some(groups) = groups.borrow_mut().as_mut()
            && !groups.iter().any(|group| group == id)
        {
            groups.push(id.to_owned());
        }
    });
}

/// BAZEL_RS_EVAL_STATS: groups the pool used speculatively, uses refused
/// (the speculation not finished, failed or its lockfile check failing),
/// and the commits of a used group.
/// The fourth: repositories the pool's lane had executed ahead
/// ([`RepositorySet::wait_eval_local`]) that published their root.
pub(crate) static EVAL_ADOPTIONS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// A group the evaluator's pool used speculatively was prepared otherwise
/// (its commit dropped the speculation): an internal error of
/// `BAZEL_RS_ANALYSIS=eval` (what the pool loaded used the speculation's
/// repositories). Taken by the evaluator's linearizer.
static EVAL_ADOPTION_MISMATCH: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Note an internal error of the evaluator's use of speculative
/// preparations (the first one is kept).
/// The prefix of an [`EVAL_ADOPTION_MISMATCH`] that is no internal error:
/// a recorded input changed during the command (the rest is the message).
pub(crate) const EVAL_INPUT_CHANGED: &str = "\u{3}input changed:";

pub(crate) fn note_eval_adoption_mismatch(text: impl FnOnce() -> String) {
    lock_ignoring_poison(&EVAL_ADOPTION_MISMATCH).get_or_insert_with(text);
}

/// The first [`EVAL_ADOPTION_MISMATCH`], taken.
pub(crate) fn take_eval_adoption_mismatch() -> Option<String> {
    lock_ignoring_poison(&EVAL_ADOPTION_MISMATCH).take()
}

/// Stops a repository set's extension speculations when dropped
/// ([`RepositorySet::start_extension_speculation`]).
pub struct ExtensionSpeculationGuard(RepositorySet);

impl Drop for ExtensionSpeculationGuard {
    fn drop(&mut self) {
        self.0.state.extension_speculation.stop();
    }
}

/// [`RepositorySet::root_extension_fixups`]: (extension, buildozer commands)
/// per fixup, and the failures.
pub type RootFixups = (Vec<(String, Vec<String>)>, Vec<String>);

/// RepoDefinitionValue (bazel/repository/RepoDefinitionValue.java): a
/// definition, or a repository overridden by a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoDefinitionValue {
    Found(RepositoryDefinition),
    Override(String),
}

/// PathFragment.create(path).toString(): `.` and `..` segments and repeated
/// separators normalized away.
fn normalize_path_fragment(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            ".." if absolute => {}
            segment => segments.push(segment),
        }
    }
    let joined = segments.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        String::new()
    } else {
        joined
    }
}

/// A repository rule invocation (RepoDefinition, bazel/repository/RepoDefinition.java)
/// as `mod show_repo` prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryDefinition {
    /// The defining `.bzl` file's unambiguous canonical label.
    pub rule_bzl: String,
    pub rule_name: String,
    /// The canonical repository name.
    pub name: String,
    pub original_name: Option<String>,
    /// The explicitly specified, type-checked attributes in call order.
    pub attributes: Vec<(String, AttrValue)>,
}

#[derive(Clone, Debug)]
pub struct RepositorySet {
    state: Arc<RepositoryState>,
}

#[path = "repository_current.rs"]
mod current;
pub use current::CurrentRefresh;

/// Ephemeral, point-in-time current-intent proof. There is deliberately no
/// deserializer, public constructor, adoption method or CARRIED conversion.
/// Historical graph switching still requires guarded whole-candidate acceptance.
#[derive(Debug)]
pub struct ProvedPublication {
    receipt: crate::repository_publication::Receipt,
}

impl ProvedPublication {
    pub fn receipt(&self) -> &crate::repository_publication::Receipt {
        &self.receipt
    }
}

/// Minted only by current, isolated group preparation, never from a receipt,
/// a persisted recipe, a pre-existing root or an invocation's prepared memo.
struct CurrentSpec {
    origin: crate::repository_publication::Origin,
    key: String,
}

#[derive(Debug)]
struct RepositoryState {
    runtime_id: u64,
    root: PathBuf,
    options: ResolverOptions,
    repository_downloads_enabled: bool,
    source_cache: PathBuf,
    absolute_source_cache: OnceLock<Result<PathBuf, String>>,
    root_module: OnceLock<Result<module_graph::RootModuleSnapshot, String>>,
    resolved: OnceLock<Result<ResolvedGraph, String>>,
    registry_roots: OnceLock<BTreeMap<String, OnceLock<Result<PathBuf, String>>>>,
    direct: OnceLock<Result<DirectRuntime, String>>,
    environment: Arc<crate::repository_environment::Snapshot>,
    host: Arc<crate::host_os::HostSnapshot>,
    /// IgnoredSubdirectoriesValue per repository, computed once per set,
    /// with what its computation observed for the analysis snapshot
    /// (W6R: replayed at every hit, crate::observed_fs::replay).
    ignored: std::sync::RwLock<crate::fast_hash::FxHashMap<String, IgnoredEntry>>,
    /// Evaluated REPO.bazel `repo()` defaults per repository, computed once
    /// per set and replayed into `observed_fs` on every hit.
    repo_args: std::sync::RwLock<crate::fast_hash::FxHashMap<String, RepoArgsEntry>>,
    /// Canonical forms of materialized roots and blocked prefixes for the
    /// link policy, memoized per invocation (published roots never move).
    /// Keyed by the path's bytes (a path spelled two ways is canonicalized
    /// twice, to the same answer), hashed: the roots of a link policy are
    /// looked up on every change of the materialized set, thousands each.
    link_canonical: std::sync::Mutex<
        std::collections::HashMap<std::ffi::OsString, PathBuf, crate::fast_hash::FxBuildHasher>,
    >,
    /// [`RepositorySet::shared_mapping`]: one shared copy per mapping table
    /// entry, by the entry's address.
    shared_mappings: std::sync::Mutex<std::collections::HashMap<usize, SharedMapping>>,
    /// The last canonical `others` of [`RepositorySet::link_policy`] per
    /// root view (materialized, sequential) with the roots it was made of.
    link_others: std::sync::Mutex<[LinkOthers; 2]>,
    /// BUILD-phase `.bzl` modules evaluated in this invocation, shared by
    /// every package that loads them (BzlLoadValue; crate::loading).
    build_bzl: crate::loading::BzlCache,
    /// The `.bzl` modules definition loads evaluated (repository rule and
    /// module extension definitions and their loads; crate::loading, W6).
    definition_bzl: crate::loading::DefinitionBzlCache,
    /// The module-phase `.bzl` globals (immutable), built on first use.
    module_globals: OnceLock<starlark::environment::Globals>,
    /// The BUILD-file and BUILD-phase `.bzl` globals (immutable), built on
    /// first use.
    build_globals: OnceLock<(
        starlark::environment::Globals,
        starlark::environment::Globals,
    )>,
    /// Pinned mode ([`RepositorySet::pinned`], crate::snapshot::replay):
    /// roots, mappings and the generated flag answer from recorded tables;
    /// the module graph is never resolved and anything else is refused.
    pinned: Option<Arc<crate::snapshot::replay::PinnedTables>>,
    /// Isolated current-intent preparation, never exposed to an Engine. Every
    /// external producer is resolved and verified without materialization before
    /// a definition or recorded runtime input can be loaded from its root.
    publication_proof: bool,
    proof_receipts: BTreeMap<String, crate::repository_publication::Receipt>,
    current_locals: std::sync::Mutex<BTreeMap<String, Arc<current::LocalResult>>>,
    current_loading: std::sync::atomic::AtomicBool,
    proof_locals: BTreeMap<String, Arc<current::LocalResult>>,
    /// Only phase-aware cquery acceptance after exact current-prefix agreement.
    /// Other/default proof callers still reject diagnostic-producing preparation.
    phase_diagnostics_agreed: bool,
    /// The record mode's replay capture: local executions become replay
    /// records, and `root()`/`mapping()` results inside replay scopes are
    /// pinned for them.
    replay: Option<Arc<crate::snapshot::replay::ReplayCapture>>,
    /// Published store trees a link crossed into, verified once per set
    /// (crate::source_links::StoreTrees).
    verified_trees: Arc<std::sync::Mutex<BTreeMap<PathBuf, bool>>>,
    /// Repository rules executing ahead of their sequential demand
    /// (parallel fetching, crate::repository_speculation).
    speculation: crate::repository_speculation::Speculations,
    /// Module roots warmed ahead of their demand (crate::module_root_warm).
    root_warmer: crate::module_root_warm::RootWarmer,
    /// Repositories a file's loads name whose extension group was not
    /// prepared yet, by group: speculated once it is (`warm_loads`).
    pending_speculation: std::sync::Mutex<BTreeMap<String, Vec<String>>>,
    /// `mod tidy`: extensions are evaluated for their eval-only value
    /// (no `use_repo` fixup warning).
    eval_only: std::sync::atomic::AtomicBool,
    /// Extension groups prepared ahead of their sequential demand
    /// (crate::extension_speculation).
    extension_speculation: crate::extension_speculation::Pool<ExtensionOutcome>,
    /// The registry module trees speculative extension preparations load
    /// from before the coordinator materializes the module
    /// ([`RepositorySet::speculative_registry_root`]), by module.
    speculative_registry_roots: OnceLock<BTreeMap<String, OnceLock<Option<PathBuf>>>>,
    /// The finished speculative preparations of extension groups, by group
    /// id, for other speculative preparations that use their repositories
    /// ([`RepositorySet::adopt_speculated_group`]).
    speculative_groups: OnceLock<BTreeMap<String, OnceLock<Arc<PreparedOrdinary>>>>,
    /// Whether the evaluator's pool may use a group's finished speculative
    /// preparation ([`RepositorySet::eval_adopt_group`]), by group id: its
    /// lockfile check passed again when first asked (`true`), or it failed,
    /// the speculation failed or was taken (`false`).
    eval_adoptable: std::sync::Mutex<BTreeMap<String, bool>>,
    /// The groups whose speculative preparation may evaluate the extension
    /// when no lockfile entry is reusable: the evaluator's pool waits for
    /// them (cold-eval P4b, [`RepositorySet::request_eval_group`]), and
    /// the groups such a preparation needs.
    eval_evaluable: std::sync::Mutex<BTreeSet<String>>,
    /// The registered toolchains' repositories waiting for their group's
    /// speculative preparation, by group id
    /// ([`RepositorySet::prepare_registrations_ahead`]).
    ahead_after_group: std::sync::Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// The registration pattern lists prepared ahead already (hashes).
    ahead_registrations: std::sync::Mutex<BTreeSet<u64>>,
    /// Why a group's speculative preparation was dropped at its commit (a
    /// recorded input changed), by group id ([`RepositorySet::note_drop_reason`]).
    drop_reasons: std::sync::Mutex<BTreeMap<String, String>>,
    /// The evaluator's phase 1 runs on its pool: what speculations wait
    /// for is prepared ahead ([`RepositorySet::ahead_scope`]).
    ahead: std::sync::atomic::AtomicBool,
    /// The groups the evaluator's pool used speculatively (their
    /// preparation must be that very one), and whether there are any.
    eval_used_groups: std::sync::Mutex<BTreeSet<String>>,
    eval_used: std::sync::atomic::AtomicBool,
    /// The adopting loads in flight and the dropped groups (locked after
    /// `eval_used_groups`, never before).
    eval_group_flight: Arc<std::sync::Mutex<GroupFlight>>,
    /// The repositories an evaluator's pool load waits for, which
    /// repository speculation may execute ahead on the finished
    /// speculative preparation of their extension group, and execute even
    /// when local ([`RepositorySet::eval_local_blocker`]).
    eval_local: std::sync::Mutex<BTreeSet<String>>,
    /// Local repositories a parked pool load requested ahead
    /// ([`RepositorySet::request_eval_local`]): speculated like
    /// `eval_local`'s, but a later load parked on one still waits for it on
    /// the lane ([`RepositorySet::eval_local_blocker`] looks at
    /// `eval_local` only).
    eval_local_ahead: std::sync::Mutex<BTreeSet<String>>,
    /// Non-local repositories whose speculation was blocked on an
    /// extension group's preparation while the evaluator's phase 1 ran on
    /// its pool (cold-p7, [`RepositorySet::note_blocked_on_group`]): their
    /// next attempts may use the finished speculative preparation of
    /// another group (adopted groups keep the outcome for the coordinator's
    /// demand, which commits those groups first: `commit_adopting`), and
    /// they are queued again once that group's speculation finished.
    adopting_ahead: std::sync::Mutex<BTreeSet<String>>,
    /// Those whose speculative execution called `execute()` (left to the
    /// sequential pass, never queued again).
    eval_local_refused: std::sync::Mutex<BTreeSet<String>>,
    /// The width extension speculations start with once the module graph
    /// is resolved (0: not armed; [`RepositorySet::start_extension_speculation`]).
    extension_speculation_armed: std::sync::atomic::AtomicUsize,
}

type IgnoredResult = Result<Arc<crate::ignored::IgnoredSubdirectories>, String>;
/// An ignored-subdirectories memo entry: the value and what computing it
/// observed (W6R).
type IgnoredEntry = (IgnoredResult, Option<Arc<crate::observed_fs::Captured>>);
type RepoArgsResult = Result<Arc<crate::package::PackageArgs>, String>;
type RepoArgsEntry = (RepoArgsResult, Option<Arc<crate::observed_fs::Captured>>);

/// What a local repository rule's execution callback observed, for its
/// replay record (crate::snapshot::replay::ReplayRecord).
struct LocalObservation {
    output: Vec<u8>,
    environ_read: bool,
    facilities: Vec<&'static str>,
    elapsed: std::time::Duration,
}

impl LocalObservation {
    fn of(
        executed: &crate::repository_ctx::ExecutedRepository,
        elapsed: std::time::Duration,
    ) -> Self {
        Self {
            output: executed.output.clone(),
            environ_read: executed.environ_read,
            facilities: executed.inputs.host_facilities.iter().copied().collect(),
            elapsed,
        }
    }
}

/// A non-local repository rule printed while it executed (print(), the
/// `execute(quiet=False)` echo, the reproducibility DEBUG lines): the
/// analysis snapshot's window captured that output, which the next
/// invocation — reusing the publication — would not print, so the run is
/// not saved even when crate::repository_store's re-probe settles the
/// execution itself.
fn taint_printed_output(canonical: &str, executed: &crate::repository_ctx::ExecutedRepository) {
    if !executed.output.is_empty() {
        crate::observed_fs::taint(crate::observed_fs::Taint::RepositoryRuleExecuted, || {
            format!("{canonical} printed {} bytes", executed.output.len())
        });
    }
}

/// The analysis snapshot's `extension-evaluated` taint of one module
/// extension evaluation, held until its result is recorded: recorded when
/// dropped (an error, a lockfile mode or window without a re-probe, a
/// failed re-probe), or turned into a provisional taint by
/// [`Self::reprobe`]. With the evaluation's downloads
/// (crate::observed_fs::NetworkSink), which only shaped its result.
struct EvaluatedTaint {
    /// `None` once re-probed.
    detail: Option<String>,
    /// The evaluation's network taints when it may be re-probed.
    network: Option<Arc<crate::observed_fs::NetworkSink>>,
    /// crate::ui::prints_on_this_thread before the evaluation.
    prints: u64,
    /// The evaluation printed (an evaluation ahead of its sequential
    /// position, on another thread: its held writes, cold-eval P4b).
    printed: bool,
}

/// What an evaluated extension group bound from its result, compared with
/// what the next command binds from the result's lockfile entry
/// ([`EvaluatedTaint::reprobe`]).
struct ReprobedGroup<'a> {
    group: &'a repository_catalog::OrdinaryGroup,
    generated_mapping: &'a BTreeMap<String, String>,
    generated_order: &'a [String],
    repositories: &'a BTreeMap<String, OrdinaryRepository>,
    explicit_attributes: &'a BTreeMap<String, Vec<String>>,
    metadata: Option<&'a crate::extension_metadata::ExtensionMetadata>,
}

impl EvaluatedTaint {
    fn new(detail: String, reprobes: bool) -> Self {
        Self {
            detail: Some(detail),
            network: reprobes.then(Arc::default),
            prints: crate::ui::prints_on_this_thread(),
            printed: false,
        }
    }

    /// The evaluated result is recorded (`entry`, the lockfile entry it
    /// writes). The next command reuses that entry instead of evaluating
    /// when its recorded inputs are up to date
    /// (SingleExtensionEvalFunction.tryGettingValueFromLockFile), so the
    /// lockfile check runs now exactly as it would run then — its recorded
    /// inputs revalidated through the recording facade
    /// (crate::lockfile_extensions::outdated_input) —, and the entry, as the
    /// next command parses it, must give the very repositories (definitions,
    /// bound attributes, names, order) and metadata this evaluation bound.
    /// Then the evaluation stands as that reuse: a snapshot saved from this
    /// run validates what the reuse would read, and the hidden lockfile's
    /// record covers the entry (crate::registry_session::RegistrySession::
    /// note_hidden_lockfile). What the evaluation itself read and downloaded
    /// only shaped the entry. Its taint becomes provisional, confirmed when
    /// the lockfiles as this command leaves them hold the entry where the
    /// next command reads it and its facts let it be reused
    /// (crate::registry_session::RegistrySession::note_settled_extension).
    /// What the evaluation (or the recording of its result) printed the next
    /// command would not print: `extension-output`, which only a snapshot
    /// serving derived hits ignores. Anything else taints as before: a
    /// download still transferring, an outdated input, any difference.
    fn reprobe(
        mut self,
        repositories: &RepositorySet,
        lock: &ExtensionLock,
        entry: &crate::lockfile::Json,
        bound: &ReprobedGroup<'_>,
    ) {
        use crate::lockfile_extensions as lx;
        if self.network.is_none() {
            return;
        }
        let checked = (|| {
            let session = repositories
                .state
                .options
                .registry_session
                .session()
                .ok_or("no lockfile")?;
            let entry = lx::reparsed_entry(&lock.id, &lock.factors, entry)
                .ok_or("its entry does not parse")?;
            // Silent: the next run's check, not this run's output (a cached
            // definition module replays its load's prints).
            let silent = crate::ui::PrivateNotes::new();
            let rebound = repositories.lock_entry_rebinds(lock, &entry, bound);
            let swallowed = silent.emitted();
            drop(silent);
            rebound?;
            if self
                .network
                .as_ref()
                .is_some_and(|network| Arc::strong_count(network) > 1)
            {
                return Err("a download still transfers".to_owned());
            }
            Ok((session, entry, swallowed))
        })();
        let (session, entry, swallowed) = match checked {
            Ok(checked) => checked,
            Err(reason) => {
                if let Some(detail) = &mut self.detail {
                    detail.push_str(&format!(" (not re-probed: {reason})"));
                }
                return;
            }
        };
        // Unique per evaluation: each is confirmed on its own.
        static EVALUATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let key = format!(
            "{} for {} (#{})",
            lock.display_id,
            lock.factors,
            EVALUATIONS.fetch_add(1, Ordering::Relaxed)
        );
        crate::observed_fs::provisional_taint(|| key.clone());
        // What it printed the next run would not print: the run may serve
        // derived hits only (they never replay the planning's stderr).
        // A print the silent rebind swallowed (a definition module's load
        // printing for the first time) is output this run did not show
        // where the next run would: exact saves are kept out the same way.
        if self.printed || crate::ui::prints_on_this_thread() != self.prints || swallowed {
            crate::observed_fs::taint(crate::observed_fs::Taint::ExtensionOutput, || {
                format!("{} printed", lock.display_id)
            });
        }
        session.note_settled_extension(crate::registry_session::SettledExtension {
            key,
            id: lock.id.clone(),
            factors: lock.factors.clone(),
            facts_version: lock.facts_version,
            entry,
        });
        self.detail = None;
        self.network = None;
    }
}

impl Drop for EvaluatedTaint {
    fn drop(&mut self) {
        if let Some(detail) = self.detail.take() {
            crate::observed_fs::taint(crate::observed_fs::Taint::ExtensionEvaluated, || detail);
        }
        if let Some(network) = self.network.take() {
            network.taint();
        }
    }
}

/// A speculation (crate::repository_speculation) whose execution formed a
/// recorded-input key that depends on the roots the sequential engine will
/// have obtained when it executes the rule
/// ([`RepositorySet::friendly_repository`]) never publishes it: it aborts
/// before the publication, and the coordinator executes the rule itself.
fn speculation_order_check() -> Result<(), String> {
    if crate::repository_speculation::active() && crate::repository_demand::take_order_dependent() {
        return Err(crate::repository_demand::order_dependent(
            "a recorded input's repository key",
        ));
    }
    Ok(())
}

/// [`RepositorySet::ahead_scope`]'s guard.
pub(crate) struct AheadScope<'a>(&'a RepositorySet, bool);

impl Drop for AheadScope<'_> {
    fn drop(&mut self) {
        self.0.state.ahead.store(self.1, Ordering::SeqCst);
    }
}

/// A speculation's held download warnings, released when it ends without
/// its output committed (crate::download_warnings).
struct ReleaseWarnings(Option<crate::download_warnings::Held>);

impl Drop for ReleaseWarnings {
    fn drop(&mut self) {
        if let Some(held) = self.0.take() {
            held.release();
        }
    }
}

thread_local! {
    /// This thread runs the speculation of a repository that may use
    /// another group's speculative preparation
    /// ([`RepositorySet::note_blocked_on_group`]).
    static ADOPTING_SPECULATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Restores [`ADOPTING_SPECULATION`].
struct AdoptingSpeculation(bool);

impl Drop for AdoptingSpeculation {
    fn drop(&mut self) {
        ADOPTING_SPECULATION.with(|flag| flag.set(self.0));
    }
}

/// `BAZEL_RS_EVAL_ADOPT_AHEAD` (on; `0` off, cold-p7): a repository
/// speculation blocked on an extension group's preparation while phase 1
/// runs on its pool uses that group's speculative preparation
/// ([`RepositorySet::note_blocked_on_group`]), waiting for it as for a
/// dependency.
fn adopting_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // snapshot-unrecorded: a scheduling switch; what the coordinator commits is the same either way.
        std::env::var_os("BAZEL_RS_EVAL_ADOPT_AHEAD").is_none_or(|value| value != "0")
    });
    *ON
}

/// Whether this thread runs a repository speculation or evaluates a module
/// extension ahead: a dependency it finds unfetched is waited for a little
/// ([`RepositorySet::published_after_requested_speculation`]).
fn waits_for_dependencies() -> bool {
    crate::repository_speculation::active() || EVALUATING_AHEAD.with(std::cell::Cell::get)
}

/// The canonical repository a no-demand sentinel (crate::repository_demand::
/// NEEDS_REPOSITORY) names when it was blocked on a direct or
/// extension-generated repository's root (`runtime N:repository:NAME`).
fn sentinel_repository(error: &str) -> Option<&str> {
    let start = error.find(crate::repository_demand::NEEDS_REPOSITORY)?;
    let rest =
        error[start + crate::repository_demand::NEEDS_REPOSITORY.len()..].strip_prefix(": ")?;
    let (subject, _) = rest.split_once(" is unfetched")?;
    let (_, key) = subject.strip_prefix("runtime ")?.split_once(':')?;
    key.strip_prefix("repository:")
}

/// The error of everything a pinned repository set does not answer.
const NOT_PINNED: &str = "not pinned for the replay of local repositories";

#[derive(Debug)]
struct DirectRuntime {
    catalog: DirectCatalog,
    groups: BTreeMap<String, DemandSlot<PreparedGroup>>,
    roots: BTreeMap<String, DemandSlot<PathBuf>>,
    ordinary: BTreeMap<String, DemandSlot<Arc<PreparedOrdinary>>>,
}

impl DirectRuntime {
    /// The root slot of a direct or extension-generated repository, if it
    /// exists yet (an extension-generated one only once its group is
    /// prepared). Never prepares or evaluates anything.
    fn root_slot(&self, canonical: &str) -> Option<&DemandSlot<PathBuf>> {
        if let Some(slot) = self.roots.get(canonical) {
            return Some(slot);
        }
        let (prefix, generated) = canonical.rsplit_once('+')?;
        self.catalog
            .ordinary_routes
            .get(prefix)
            .and_then(|id| self.ordinary.get(id))
            .and_then(DemandSlot::ready)
            .and_then(|prepared| prepared.repositories.get(generated))
            .map(|repository| &repository.root)
    }

    /// The sequential engine has obtained `slot`'s root (W6 review F2 and
    /// its follow-up): it counts for [`RepositorySet::sequential_roots`],
    /// and so does every root the warm-reuse probe that published it
    /// obtained ([`DemandSlot::obtained`]), transitively — the evaluation
    /// the sequential engine runs instead of that probe demands them. A
    /// root that already counted had its own marked when it began to
    /// count. Only filled slots count; nothing is evaluated.
    ///
    /// What each publishing probe observed reaches the analysis snapshot's
    /// recording here, with the root (W6R, [`DemandSlot::observations`]):
    /// the sequential engine's evaluation of the root observes the same.
    fn mark_sequential(&self, slot: &DemandSlot<PathBuf>) {
        if slot.ready().is_none() {
            return;
        }
        slot.note_sequential();
        let replay = crate::observed_fs::hook(crate::observed_fs::Hook::Probe);
        if replay {
            crate::observed_fs::replay_some(slot.observations());
        }
        let mut pending: Vec<&str> = slot.obtained().iter().map(String::as_str).collect();
        while let Some(canonical) = pending.pop() {
            let Some(obtained) = self.root_slot(canonical) else {
                continue;
            };
            if obtained.ready().is_none() || obtained.sequential().is_some() {
                continue;
            }
            obtained.note_sequential();
            if replay {
                crate::observed_fs::replay_some(obtained.observations());
            }
            pending.extend(obtained.obtained().iter().map(String::as_str));
        }
    }
}

#[derive(Debug)]
struct PreparedGroup {
    definition: repository_rule::RuleDefinition,
    loaded: loading::LoadedDefinition,
    label: Label,
    attributes: Vec<BTreeMap<String, AttrValue>>,
    /// Serialized source-digest entries of `loaded.sources`, computed ONCE
    /// when the group is prepared (review R1): every sibling repository
    /// frames only these digests + its own attributes/mappings into its
    /// spec key. Bytes (not a `Value` tree) so per-repo framing streams.
    source_entries: std::sync::OnceLock<Result<Vec<u8>, String>>,
}

impl PreparedGroup {
    /// The definition closure as the spec key frames it
    /// ([`spec_closure_bytes`]).
    fn source_entries(&self) -> Result<&[u8], String> {
        self.source_entries
            .get_or_init(|| spec_closure_bytes(&self.loaded))
            .as_deref()
            .map_err(Clone::clone)
    }
}

/// [`spec_closure_bytes`] as a raw JSON value (embedded in a provenance).
fn closure_value(
    loaded: &loading::LoadedDefinition,
) -> Result<Box<serde_json::value::RawValue>, String> {
    let bytes = spec_closure_bytes(loaded)?;
    serde_json::value::RawValue::from_string(
        String::from_utf8(bytes)
            .map_err(|e| format!("cannot serialize repository provenance: {e}"))?,
    )
    .map_err(|e| format!("cannot serialize repository provenance: {e}"))
}

/// A definition closure as specification keys frame it (repo-mapping-key):
/// each `.bzl` file's SHA-256 by label and the repository mapping entries
/// its loads and top-level `Label()` calls USED (from, apparent name,
/// canonical result; BzlLoadValue.getRecordedRepoMappings), sorted — not
/// the whole mapping of every file's repository, which changes whenever a
/// module gains an unrelated dependency (Bazel's predeclared inputs hash
/// covers the transitive `.bzl` digest and the recorded repo mapping
/// entries, DigestWriter.computePredeclaredInputHash). Mapping lookups
/// while a rule runs are recorded inputs (crate::repository_warm version
/// 5). The content identity keeps the full provenance bytes.
fn spec_closure_bytes(loaded: &loading::LoadedDefinition) -> Result<Vec<u8>, String> {
    #[derive(serde::Serialize)]
    struct Closure<'a> {
        digests: BTreeMap<&'a str, String>,
        repo_mappings: BTreeSet<(&'a str, &'a str, Option<&'a str>)>,
    }
    let closure = Closure {
        digests: loaded
            .sources
            .iter()
            .map(|(label, source)| {
                use sha2::Digest as _;
                (
                    label.as_str(),
                    format!("{:x}", sha2::Sha256::digest(&source.bytes)),
                )
            })
            .collect(),
        repo_mappings: loaded
            .repo_mappings
            .iter()
            .map(|entry| {
                (
                    entry.from.as_str(),
                    entry.apparent.as_str(),
                    entry.canonical.as_deref(),
                )
            })
            .collect(),
    };
    serde_json::to_vec(&closure).map_err(|e| format!("cannot serialize repository provenance: {e}"))
}

/// Serialize one direct provenance object with `sources` rendered from
/// `sources_json` (the full `SourceProvenance` map for the content
/// identity, or the group's cached digest entries for the spec key).
/// Field order is the historical `serde_json::json!` order
/// (preserve_order: insertion order), so both renderings stay
/// byte-identical to the forms they replace.
#[allow(clippy::too_many_arguments)]
fn write_direct_provenance<W: std::io::Write>(
    out: &mut W,
    group: &crate::repository_catalog::DirectGroup,
    prepared: &PreparedGroup,
    attributes: &BTreeMap<String, AttrValue>,
    sources_json: &[u8],
) -> Result<(), String> {
    fn field<W: std::io::Write>(
        out: &mut W,
        first: &mut bool,
        name: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), String> {
        if !*first {
            out.write_all(b",").map_err(io_err)?;
        }
        *first = false;
        out.write_all(
            serde_json::to_string(name)
                .map_err(|e| format!("cannot serialize repository provenance: {e}"))?
                .as_bytes(),
        )
        .map_err(io_err)?;
        out.write_all(b":").map_err(io_err)?;
        serde_json::to_writer(&mut *out, value)
            .map_err(|e| format!("cannot serialize repository provenance: {e}"))
    }
    fn io_err(e: std::io::Error) -> String {
        format!("cannot serialize repository provenance: {e}")
    }
    out.write_all(b"{").map_err(io_err)?;
    let mut first = true;
    // v2 (repo-mapping-key): the definition closure as
    // [`spec_closure_bytes`] (digests and the mapping entries its loads
    // used), no whole owner or repository mapping.
    field(out, &mut first, "profile", &"direct-file-template-v2")?;
    field(out, &mut first, "owner", &group.owner)?;
    field(out, &mut first, "raw_identity", &group.raw_identity)?;
    field(out, &mut first, "public_label", &prepared.label.to_string())?;
    field(
        out,
        &mut first,
        "definition_identity",
        &prepared.definition.identity,
    )?;
    // sources: pre-rendered bytes (full closure or digest entries).
    if !first {
        out.write_all(b",").map_err(io_err)?;
    }
    first = false;
    out.write_all(b"\"sources\":").map_err(io_err)?;
    out.write_all(sources_json).map_err(io_err)?;
    field(out, &mut first, "attributes", &attributes)?;
    field(out, &mut first, "schema", &prepared.definition.schema)?;
    field(out, &mut first, "local", &prepared.definition.local)?;

    if prepared.definition.configure {
        field(out, &mut first, "configure", &true)?;
    }
    if !prepared.definition.environ.is_empty() {
        field(out, &mut first, "environ", &prepared.definition.environ)?;
    }
    out.write_all(b"}").map_err(io_err)?;
    Ok(())
}

/// The direct provenance bytes: the specification's and the content
/// identity's (execute path only).
fn direct_provenance_bytes(
    prepared: &PreparedGroup,
    group: &crate::repository_catalog::DirectGroup,
    attributes: &BTreeMap<String, AttrValue>,
) -> Result<Vec<u8>, String> {
    let sources = prepared.source_entries()?;
    let mut out = Vec::with_capacity(sources.len() + 1024);
    write_direct_provenance(&mut out, group, prepared, attributes, sources)?;
    Ok(out)
}

#[derive(Debug)]
struct PreparedOrdinary {
    loaded: loading::LoadedDefinition,
    generated_mapping: BTreeMap<String, String>,
    repositories: BTreeMap<String, OrdinaryRepository>,
    /// The group's provenance bytes ([`PreparedOrdinary::provenance`]):
    /// set at preparation when `recipe` is `None`, else on first use.
    provenance: OnceLock<Vec<u8>>,
    /// What regenerates `provenance` besides the fields above, when the
    /// bytes are not retained (MEM2): with a lockfile they depend on
    /// nothing the extension's evaluation observed, and only a repository
    /// that executes reads them again, so a warm run drops them right
    /// after hashing (~134 MB of JSON on ~/code: every generated
    /// repository's spec, schema included, of go_deps and pip).
    recipe: Option<ProvenanceRecipe>,
    /// Per-canonical-name spec digest cache (review R1), with what the
    /// digest's computation observed for the analysis snapshot (W6R: the
    /// declared environment; replayed at every hit).
    spec_keys: std::sync::Mutex<BTreeMap<String, SpecKeyEntry>>,
    /// The extension's metadata (`extension_metadata`), for `mod tidy`.
    metadata: Option<crate::extension_metadata::ExtensionMetadata>,
    /// SingleExtensionFunction's import check (a root or other module
    /// imports a repository the extension did not generate): the group's
    /// evaluation stands (SingleExtensionEvalFunction, which `mod tidy`
    /// reads), every other use fails with this error.
    import_error: Option<String>,
    /// SHA-256 of `provenance`, computed ONCE per prepared group:
    /// `specification_digest_bytes` framed these bytes into every
    /// sibling's spec key, re-hashing the whole (closure-bearing) group
    /// provenance per repository — the ordinary-path twin of the direct
    /// 64 GB re-hash. The per-repo key now mixes this digest instead.
    provenance_digest: [u8; 32],
}

/// How long a committed load's probe waits for the speculation executing
/// the repository it demands ([`RepositorySet::published_after_speculation`]):
/// a warm reuse takes milliseconds; a long execution (a download) is not
/// worth a parked loading worker — the unit aborts as before and re-runs
/// once the root is published, or inline at its slot.
const SPECULATION_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a repository speculation (or an extension evaluated ahead)
/// waits for the speculation of a repository it needs that is queued or
/// runs ([`RepositorySet::published_after_requested_speculation`]): long
/// enough for a dependency's fetch on a loaded host, so that the rule does
/// not run again from the start (its `execute()` calls twice); bounded, as
/// two speculations waiting for each other (a cycle the sequential engine
/// reports) or a pool whose workers all wait end in the sentinel.
const DEPENDENCY_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often a dependency wait checks whether it should end
/// ([`dependency_wait_ends`]).
const DEPENDENCY_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// A speculation's wait for a root the coordinator evaluates ends early
/// when the speculation was cancelled or the coordinator now waits for it
/// (it demanded it, so it cannot also finish that root: the speculation
/// blocks and the coordinator executes the rule).
fn dependency_wait_ends() -> bool {
    crate::repository_speculation::cancelled()
        || crate::repository_speculation::demanded_now()
        || (EVALUATING_AHEAD.with(std::cell::Cell::get) && crate::extension_speculation::demanded())
}

/// The error of a speculative extension preparation that is not
/// eligible (never shown: the coordinator prepares the group itself).
const INELIGIBLE: &str = "extension preparation not speculated";

/// The error of a speculative extension preparation that evaluated the
/// extension but whose result its commit could not record silently
/// (cold-eval P4b; never shown, and never attempted again: the coordinator
/// evaluates the extension itself).
const NOT_KEPT: &str = "extension evaluation ahead not kept";

/// What the commit of a speculative extension preparation checks again
/// (crate::extension_speculation): the lockfile entry the preparation
/// reused, with what forms its lock key.
#[derive(Clone, Debug)]
struct SpeculatedLock {
    definition: crate::module_extension::ExtensionDefinition,
    factors: String,
    /// The reused entry; for an evaluation ahead, the entry its result
    /// records.
    entry: crate::lockfile::Json,
    /// An evaluation ahead (no reusable entry; cold-eval P4b).
    evaluated: Option<Arc<EvaluatedAhead>>,
}

/// What a speculative extension preparation that evaluated the extension
/// (no lockfile entry to reuse: cold-eval P4b, docs/COLD_ANALYSIS.md
/// "Module extensions evaluated ahead") holds back for its commit, which
/// records the result and re-probes it where the sequential engine does.
#[derive(Debug)]
struct EvaluatedAhead {
    /// The lockfile state the evaluation saw (the commit's must be the
    /// same, with no reusable entry).
    lock: ExtensionLock,
    /// The evaluation (its repositories taken).
    execution: crate::extension_ctx::ExtensionExecution,
    /// The generated repositories' lockfile specs.
    specs: Vec<(String, crate::lockfile::Json)>,
    /// The re-probe's inputs ([`ReprobedGroup`]).
    generated_order: Vec<String>,
    explicit_attributes: BTreeMap<String, Vec<String>>,
    /// The evaluation's [`EvaluatedTaint`] detail and network sink (taken
    /// by the commit: its reference count tells a transfer still running).
    detail: String,
    network: std::sync::Mutex<Option<Arc<crate::observed_fs::NetworkSink>>>,
    /// Whether the evaluation itself printed.
    printed: bool,
    /// The evaluation failed with this error (`execution` holds what it
    /// read; nothing was generated): the commit fails the group with it.
    failure: Option<String>,
    /// A failed evaluation's definition (there is no preparation).
    loaded: Option<loading::LoadedDefinition>,
}

thread_local! {
    /// The speculative preparation on this thread may evaluate its
    /// extension when no lockfile entry is reusable (cold-eval P4b: the
    /// evaluator's pool waits for it, crate::repository's
    /// `request_eval_group`).
    static EVALUATE_AHEAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This thread evaluates a module extension ahead of its sequential
    /// position right now: a recorded input's repository key is formed
    /// as a repository speculation forms it
    /// ([`RepositorySet::speculative_friendly_repository`]).
    static EVALUATING_AHEAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The evaluation ahead on this thread failed: what its commit checks
    /// (`compute_ordinary`, for `extension_speculation_job`).
    static FAILED_AHEAD: std::cell::RefCell<Option<SpeculatedLock>> =
        const { std::cell::RefCell::new(None) };
}

/// A finished speculative extension preparation, for the coordinator's
/// commit ([`RepositorySet::commit_extension_speculation`]).
#[derive(Debug)]
struct ExtensionOutcome {
    /// `None`: an evaluation ahead that failed (`lock.evaluated.failure`).
    prepared: Option<Arc<PreparedOrdinary>>,
    /// Its transfers' download warnings (in `output` too): released when
    /// the commit drops it (crate::download_warnings).
    warnings: crate::download_warnings::Held,
    /// The speculative preparations of other groups it used, in first-use
    /// order ([`RepositorySet::adopt_speculated_group`]).
    adopted: Adopted,
    lock: SpeculatedLock,
    /// Its console writes, in order.
    output: Vec<crate::ui::Deferred>,
    /// What it observed for the analysis snapshot.
    observations: Option<Arc<crate::observed_fs::Captured>>,
    /// The direct and generated repository roots it obtained.
    obtained: Vec<String>,
    /// The registry module roots it loaded from before they were
    /// materialized, in first-use order, with the trees it used.
    registry_roots: Vec<(String, PathBuf)>,
    /// What its definition loads added to the definition `.bzl` cache.
    definitions: crate::loading::SpeculativeDefinitions,
}

/// The other groups' speculative preparations a speculative extension
/// preparation used, by group id ([`ExtensionOutcome::adopted`]).
type Adopted = Vec<(String, Arc<PreparedOrdinary>)>;

thread_local! {
    /// The registry module roots the speculative extension preparation on
    /// this thread loaded from ([`ExtensionOutcome::registry_roots`]).
    static SPECULATIVE_ROOTS: std::cell::RefCell<Vec<(String, PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The other groups' speculative preparations the speculative
    /// extension preparation on this thread used
    /// ([`ExtensionOutcome::adopted`]), and whether it had written to the
    /// console before it used one of them.
    static ADOPTED: std::cell::RefCell<(Adopted, bool)> =
        const { std::cell::RefCell::new((Vec::new(), false)) };
}

/// An ordinary group's provenance parts that its [`PreparedOrdinary`]
/// does not keep otherwise (lockfile case only: no evaluation-derived
/// module tags, inputs or watched environment are part of the bytes).
#[derive(Debug)]
struct ProvenanceRecipe {
    public_label: String,
    symbol: String,
    prefix: String,
    tag_classes: BTreeMap<String, BTreeMap<String, crate::custom_rule::AttrSpec>>,
    source_guards: Vec<serde_json::Value>,
    root_has_non_dev_dependency: bool,
    imports: Vec<serde_json::Value>,
    host_os: Option<String>,
    host_arch: Option<String>,
    environ: crate::repository_environment::DeclaredEnvironment,
}

/// The provenance profile of an ordinary extension group. v2: the group's
/// provenance no longer holds its repositories and their mapping — each
/// generated repository's spec key and identity frame its own
/// specification instead ([`PreparedOrdinary::spec_key`],
/// [`PreparedOrdinary::framed_provenance`]), like Bazel's marker file,
/// whose rule key is the repository's own definition and attributes
/// (DigestWriter): a sibling added or changed (a requirements bump) no
/// longer re-executes every repository of the group.
///
/// v3 (repo-mapping-key): the definition closure as [`spec_closure_bytes`]
/// (each `.bzl` file's digest and the mapping entries its loads used)
/// instead of every file's bytes and its repository's whole mapping, which
/// changed whenever a module gained an unrelated dependency.
const ORDINARY_PROFILE: &str = "ordinary-file-template-v3";

/// The provenance of an ordinary extension group: hashed into every
/// generated repository's spec key and identity, with the repository's own
/// specification. Field order is the serialized key order.
#[derive(serde::Serialize)]
struct OrdinaryProvenance<'a> {
    profile: &'static str,
    public_label: String,
    symbol: &'a str,
    prefix: &'a str,
    /// The definition closure as [`spec_closure_bytes`] (v3): digests and
    /// the mapping entries its loads used, not whole mappings.
    sources: &'a serde_json::value::RawValue,
    tag_classes: &'a BTreeMap<String, BTreeMap<String, crate::custom_rule::AttrSpec>>,
    modules: &'a [crate::extension_ctx::BoundModule],
    source_guards: &'a [serde_json::Value],
    root_has_non_dev_dependency: bool,
    /// The participants' `use_repo` imports: checked (the group's import
    /// error), never framed (v3): which apparent names see a generated
    /// repository is the importing modules' mapping, not an input of the
    /// repository (Bazel's usages trimmed for evaluation drop them too).
    #[serde(skip)]
    #[allow(dead_code)]
    imports: &'a [serde_json::Value],
    #[serde(skip_serializing_if = "crate::host_os::HostFactors::is_empty")]
    host_factors: crate::host_os::HostFactors<'a>,
    /// Recorded module_ctx inputs (watched files and directories,
    /// non-hermetic host facilities); omitted when there are none.
    #[serde(skip_serializing_if = "Option::is_none")]
    extension_inputs: Option<ExtensionInputs<'a>>,
    /// module_extension(environ=...) declarations and the digest of
    /// declared/module_ctx.getenv observations; omitted when empty
    /// so existing extension identities are unchanged.
    #[serde(skip_serializing_if = "crate::repository_environment::DeclaredEnvironment::is_empty")]
    environ: &'a crate::repository_environment::DeclaredEnvironment,
    #[serde(skip_serializing_if = "Option::is_none")]
    watched_env: Option<&'a crate::repository_environment::WatchedEnvironment>,
}

#[derive(serde::Serialize)]
struct ExtensionInputs<'a> {
    version: u8,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    files: &'a [crate::repository_ctx::FileInput],
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    host_facilities: &'a BTreeSet<&'static str>,
}

impl PreparedOrdinary {
    /// The group's provenance bytes: retained ones, or regenerated once
    /// from the recipe and checked against the digest taken at
    /// preparation (so a regeneration can never silently change a key).
    fn provenance(&self) -> Result<&[u8], String> {
        if let Some(bytes) = self.provenance.get() {
            return Ok(bytes);
        }
        let recipe = self.recipe.as_ref().ok_or_else(|| {
            "internal error: an ordinary extension provenance neither retained nor regenerable"
                .to_owned()
        })?;
        let closure = closure_value(&self.loaded)?;
        let mut bytes = bounded_provenance(
            &OrdinaryProvenance {
                profile: ORDINARY_PROFILE,
                public_label: recipe.public_label.clone(),
                symbol: &recipe.symbol,
                prefix: &recipe.prefix,
                sources: &closure,
                tag_classes: &recipe.tag_classes,
                modules: &[],
                source_guards: &recipe.source_guards,
                root_has_non_dev_dependency: recipe.root_has_non_dev_dependency,
                imports: &recipe.imports,
                host_factors: crate::host_os::HostFactors::from_parts(
                    recipe.host_os.as_deref(),
                    recipe.host_arch.as_deref(),
                ),
                extension_inputs: None,
                environ: &recipe.environ,
                watched_env: None,
            },
            usize::MAX,
        )?;
        let digest: [u8; 32] = {
            use sha2::Digest as _;
            sha2::Sha256::digest(&bytes).into()
        };
        if digest != self.provenance_digest {
            return Err(format!(
                "internal error: the regenerated provenance of module extension {}%{} differs from the prepared one",
                recipe.public_label, recipe.symbol
            ));
        }
        // Kept from now on: a cold run executes many of the group's
        // repositories (the sink grows by doubling, so drop the slack).
        bytes.shrink_to_fit();
        Ok(self.provenance.get_or_init(|| bytes))
    }

    /// Length-framed provenance bytes for one repository of this group:
    /// canonical name + the group's shared provenance bytes. Built ON
    /// DEMAND and returned unretained (perf follow-up 2): caching a copy
    /// per canonical name held a full ~31 MB provenance copy per executed
    /// repository forever (a cold run executing ~2,058 repositories would
    /// hold ~64 GB), and each canonical name executes at most once per
    /// process, so a cache could never be hit twice. The caller
    /// (materialize_lazy) runs this only on the execute path.
    fn framed_provenance(&self, repository: &OrdinaryRepository) -> Result<Vec<u8>, String> {
        let canonical_name = repository.canonical_name.as_str();
        let provenance = self.provenance()?;
        let specification = repository_specification(repository)?;
        let mut framed =
            Vec::with_capacity(24 + canonical_name.len() + provenance.len() + specification.len());
        framed.extend_from_slice(&(canonical_name.len() as u64).to_le_bytes());
        framed.extend_from_slice(canonical_name.as_bytes());
        framed.extend_from_slice(&(provenance.len() as u64).to_le_bytes());
        framed.extend_from_slice(provenance);
        framed.extend_from_slice(&(specification.len() as u64).to_le_bytes());
        framed.extend_from_slice(&specification);
        Ok(framed)
    }

    /// Spec digest for one repository, cached per canonical name.
    /// Mixes the group's ONCE-computed provenance digest with only the
    /// per-repository frame (canonical name, its own specification, host,
    /// environment), so a warm run never re-hashes the shared closure bytes
    /// per sibling.
    fn spec_key(
        &self,
        repositories: &RepositorySet,
        repository: &OrdinaryRepository,
    ) -> Result<String, String> {
        let canonical_name = repository.canonical_name.as_str();
        if let Ok(cache) = self.spec_keys.lock()
            && let Some((key, observations)) = cache.get(canonical_name)
        {
            // A worker's probe may have computed it (W6R): the sequential
            // engine's computation reads the declared environment here.
            if crate::observed_fs::hook(crate::observed_fs::Hook::Spec) {
                crate::observed_fs::replay_some(observations.as_ref());
            }
            return Ok(key.clone());
        }
        let specification: [u8; 32] = {
            use sha2::Digest as _;
            sha2::Sha256::digest(repository_specification(repository)?).into()
        };
        let (key, observations) = crate::observed_fs::capture(|| {
            crate::repository_warm::specification_digest_mixed(
                repositories,
                canonical_name,
                &self.provenance_digest,
                &specification,
                &repository.definition.environ,
            )
        });
        let key = key?;
        if let Ok(mut cache) = self.spec_keys.lock() {
            cache
                .entry(canonical_name.to_owned())
                .or_insert((key.clone(), observations));
        }
        Ok(key)
    }
}

/// One extension-generated repository's own specification (definition,
/// attributes, names; [`OrdinaryRepository`]'s serialized form), framed into
/// its spec key and identity beside its group's provenance
/// ([`ORDINARY_PROFILE`]).
fn repository_specification(repository: &OrdinaryRepository) -> Result<Vec<u8>, String> {
    serde_json::to_vec(repository)
        .map_err(|error| format!("cannot serialize repository specification: {error}"))
}

/// A cached ordinary spec key and what computing it observed (W6R).
type SpecKeyEntry = (String, Option<Arc<crate::observed_fs::Captured>>);

#[derive(Debug)]
struct OrdinaryRepository {
    definition: repository_rule::RuleDefinition,
    attributes: BTreeMap<String, AttrValue>,
    /// The explicitly specified attributes in call order (RepoRule.instantiate
    /// keeps only those, bazel/repository/RepoRule.java:110-117), for `mod
    /// show_repo`'s RepoDefinition.
    explicit: Vec<String>,
    original_name: String,
    canonical_name: String,
    root: DemandSlot<PathBuf>,
}

impl serde::Serialize for OrdinaryRepository {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let has_environ = !self.definition.environ.is_empty();
        let configure = self.definition.configure;
        let mut value = serializer.serialize_struct(
            "RepositorySpec",
            6 + usize::from(has_environ) + usize::from(configure),
        )?;
        value.serialize_field("definition_identity", &self.definition.identity)?;
        value.serialize_field("schema", &self.definition.schema)?;
        value.serialize_field("local", &self.definition.local)?;
        // Omitted when false so pre-existing provenance bytes/keys are unchanged.
        if configure {
            value.serialize_field("configure", &true)?;
        }
        value.serialize_field("attributes", &self.attributes)?;
        value.serialize_field("canonical_name", &self.canonical_name)?;
        value.serialize_field("original_name", &self.original_name)?;
        if has_environ {
            value.serialize_field("environ", &self.definition.environ)?;
        }
        value.end()
    }
}

// Stream borrowed provenance instead of first cloning potentially large
// defaults into serde_json::Value trees. Check the limit before buffer growth.
fn bounded_provenance(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>, String> {
    struct Sink {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other(
                    "ordinary extension host provenance limit exceeded",
                ));
            }
            let required = self.bytes.len() + bytes.len();
            if required > self.bytes.capacity() {
                let capacity = required
                    .max(self.bytes.capacity().saturating_mul(2))
                    .min(self.limit);
                self.bytes
                    .try_reserve_exact(capacity - self.bytes.len())
                    .map_err(std::io::Error::other)?;
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Sink {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut sink, value)
        .map_err(|e| format!("cannot serialize ordinary extension provenance: {e}"))?;
    Ok(sink.bytes)
}

const _: fn() = || {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<RepositorySet>();
    send_sync::<PreparedGroup>();
    send_sync::<PreparedOrdinary>();
};

impl RepositorySet {
    pub fn new(root: PathBuf) -> Self {
        Self::with_options(root, ResolverOptions::default())
    }

    pub fn with_options(root: PathBuf, options: ResolverOptions) -> Self {
        Self::configured(root, options, PathBuf::from("bazel-rs-out/repositories"))
    }

    fn configured(root: PathBuf, options: ResolverOptions, source_cache: PathBuf) -> Self {
        Self::configured_environment(
            root,
            options,
            source_cache,
            Arc::default(),
            Arc::default(),
            true,
        )
    }

    fn configured_environment(
        root: PathBuf,
        options: ResolverOptions,
        source_cache: PathBuf,
        environment: Arc<crate::repository_environment::Snapshot>,
        host: Arc<crate::host_os::HostSnapshot>,
        repository_downloads_enabled: bool,
    ) -> Self {
        Self {
            state: Arc::new(RepositoryState {
                runtime_id: NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed),
                source_cache,
                absolute_source_cache: OnceLock::new(),
                root,
                options,
                repository_downloads_enabled,
                root_module: OnceLock::new(),
                resolved: OnceLock::new(),
                registry_roots: OnceLock::new(),
                direct: OnceLock::new(),
                environment,
                host,
                ignored: std::sync::RwLock::default(),
                repo_args: std::sync::RwLock::default(),
                link_canonical: std::sync::Mutex::default(),
                shared_mappings: std::sync::Mutex::default(),
                link_others: std::sync::Mutex::default(),
                build_bzl: crate::loading::BzlCache::default(),
                definition_bzl: crate::loading::DefinitionBzlCache::default(),
                module_globals: OnceLock::new(),
                build_globals: OnceLock::new(),
                pinned: None,
                publication_proof: false,
                proof_receipts: BTreeMap::new(),
                current_locals: Default::default(),
                current_loading: Default::default(),
                proof_locals: BTreeMap::new(),
                phase_diagnostics_agreed: false,
                replay: crate::snapshot::replay::global(),
                verified_trees: Arc::default(),
                speculation: Default::default(),
                root_warmer: Default::default(),
                pending_speculation: Default::default(),
                eval_only: Default::default(),
                extension_speculation: Default::default(),
                speculative_registry_roots: OnceLock::new(),
                speculative_groups: OnceLock::new(),
                eval_adoptable: Default::default(),
                eval_evaluable: Default::default(),
                ahead_after_group: Default::default(),
                ahead_registrations: Default::default(),
                drop_reasons: Default::default(),
                ahead: std::sync::atomic::AtomicBool::new(false),
                eval_used_groups: Default::default(),
                eval_group_flight: Default::default(),
                eval_used: Default::default(),
                eval_local: Default::default(),
                eval_local_ahead: Default::default(),
                adopting_ahead: Default::default(),
                eval_local_refused: Default::default(),
                extension_speculation_armed: Default::default(),
            }),
        }
    }

    /// A repository set for replaying local repository rules
    /// (crate::snapshot::replay): `root`, `mapping`, label parsing, the
    /// link policy and the generated flag answer from `tables` (the main
    /// repository is `tables.main_root`, the store `tables.source_cache`);
    /// it never reads MODULE.bazel, resolves the module graph, builds the
    /// extension catalog, prepares groups or materializes anything, and any
    /// repository or mapping the tables lack is an error (a miss).
    pub(crate) fn pinned(
        tables: crate::snapshot::replay::PinnedTables,
        options: ResolverOptions,
        environment: crate::repository_environment::Snapshot,
        repository_downloads_enabled: bool,
    ) -> Self {
        let mut set = Self::configured_environment(
            tables.main_root.clone(),
            options,
            tables.source_cache.clone(),
            Arc::new(environment),
            Arc::default(),
            repository_downloads_enabled,
        );
        let state = Arc::get_mut(&mut set.state).expect("a new repository state is unshared");
        state.pinned = Some(Arc::new(tables));
        state.replay = None;
        set
    }

    /// Record local executions and pinned tables into `capture` (tests; the
    /// record mode installs a process-wide capture instead).
    #[cfg(test)]
    pub(crate) fn with_replay_capture(
        self,
        capture: Arc<crate::snapshot::replay::ReplayCapture>,
    ) -> Self {
        let mut set = Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            self.state.source_cache.clone(),
            self.state.environment.clone(),
            self.state.host.clone(),
            self.state.repository_downloads_enabled,
        );
        Arc::get_mut(&mut set.state)
            .expect("a new repository state is unshared")
            .replay = Some(capture);
        set
    }

    fn pinned_tables(&self) -> Option<&crate::snapshot::replay::PinnedTables> {
        self.state.pinned.as_deref()
    }

    /// Whether phase-1 package prefetch (crate::prefetch) may run against
    /// this set: never for a pinned (replaying) set. A set that records for
    /// replay (the analysis snapshot's capture of local repository rules)
    /// allows it (W6R): its root/mapping capture records inside replay
    /// scopes, which only the coordinator opens (group preparation and
    /// local executions are coordinator-only; [`Self::replay_scope`]), so
    /// it sees exactly the sequential demands.
    pub(crate) fn prefetch_allowed(&self) -> bool {
        self.state.pinned.is_none()
            // Workers never resolve the module graph (a lazily resolving
            // worker could fetch outside the guard).
            && self.state.resolved.get().is_some_and(Result::is_ok)
    }

    /// Whether the demand a no-demand sentinel (`error`, see
    /// crate::repository_demand::NEEDS_REPOSITORY) was blocked on has been
    /// satisfied since: its slot holds a value now (a group the
    /// coordinator prepared, a root it materialized). Reads ready slots
    /// only — never evaluates anything. `false` when the blocking demand
    /// cannot be identified (crate::prefetch then leaves the package to
    /// the sequential path).
    pub(crate) fn sentinel_ready(&self, error: &str) -> bool {
        let Some(start) = error.find(crate::repository_demand::NEEDS_REPOSITORY) else {
            return false;
        };
        let rest = &error[start + crate::repository_demand::NEEDS_REPOSITORY.len()..];
        let Some(rest) = rest.strip_prefix(": ") else {
            return false;
        };
        let Some((subject, _)) = rest.split_once(" is unfetched") else {
            return false;
        };
        if let Some(repository) = subject.strip_prefix("repository @@") {
            // A module repository's materialization slot (guarded_root_slot).
            return self
                .state
                .registry_roots
                .get()
                .and_then(|roots| roots.get(repository))
                .is_some_and(|slot| slot.get().is_some());
        }
        let Some((_, key)) = subject
            .strip_prefix("runtime ")
            .and_then(|rest| rest.split_once(':'))
        else {
            return false;
        };
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return false;
        };
        if let Some(id) = key.strip_prefix("prepare:ordinary:") {
            return runtime
                .ordinary
                .get(id)
                .is_some_and(|slot| slot.ready().is_some());
        }
        if let Some(id) = key.strip_prefix("prepare:") {
            return runtime
                .groups
                .get(id)
                .is_some_and(|slot| slot.ready().is_some());
        }
        let Some(canonical) = key.strip_prefix("repository:") else {
            return false;
        };
        if let Some(slot) = runtime.roots.get(canonical) {
            return slot.ready().is_some();
        }
        let Some((prefix, name)) = canonical.rsplit_once('+') else {
            return false;
        };
        runtime
            .catalog
            .ordinary_routes
            .get(prefix)
            .and_then(|id| runtime.ordinary.get(id))
            .and_then(|slot| slot.ready())
            .and_then(|prepared| prepared.repositories.get(name))
            .is_some_and(|repository| repository.root.ready().is_some())
    }

    /// Whether this set records local executions for replay (the record
    /// mode's capture): only then is a live execution's output collected
    /// (crate::repository_ctx).
    pub(crate) fn records_for_replay(&self) -> bool {
        self.state.replay.is_some()
    }

    /// Give the replay capture this set's configuration (the first set
    /// wins), when it records for replay; false otherwise. A local rule's
    /// execution does it; so does a portable `map_each`, whose module a hit
    /// loads against the pinned tables even without local rules
    /// (crate::snapshot::mapper).
    pub(crate) fn note_replay_context(&self) -> bool {
        let Some(capture) = &self.state.replay else {
            return false;
        };
        let Ok(source_cache) = self.source_cache_path() else {
            return false;
        };
        self.set_replay_context(capture, source_cache);
        true
    }

    fn set_replay_context(
        &self,
        capture: &crate::snapshot::replay::ReplayCapture,
        source_cache: &Path,
    ) {
        capture.set_context(|| crate::snapshot::replay::CaptureContext {
            options: self.state.options.clone(),
            environment: self.state.environment.fresh(),
            downloads_enabled: self.state.repository_downloads_enabled,
            main_root: self.state.root.clone(),
            source_cache: source_cache.to_path_buf(),
        });
    }

    /// The replay capture, while a replay scope is open on this thread.
    fn capturing(&self) -> Option<&crate::snapshot::replay::ReplayCapture> {
        self.state
            .replay
            .as_deref()
            .filter(|_| crate::snapshot::replay::in_scope())
    }

    /// Open a replay scope on this thread when this set records for replay:
    /// the `root()` and `mapping()` results until the guard drops are
    /// pinned (definition loads of repository rules, local executions).
    fn replay_scope(&self) -> Option<crate::snapshot::replay::Scope> {
        // A speculative extension preparation's definition loads pin
        // nothing: its commit pins what they would have pinned
        // (crate::loading::commit_speculative_definitions).
        if crate::extension_speculation::active() || eval_local_speculation() {
            return None;
        }
        // Phase-1 prefetch runs beside the record mode's capture (W6R):
        // a loading worker never opens a scope (it cannot prepare a group
        // or execute a local rule: the no-demand sentinel).
        debug_assert!(
            !crate::repository_demand::no_demand_active(),
            "a replay scope on a no-demand thread"
        );
        self.state
            .replay
            .is_some()
            .then(crate::snapshot::replay::scope)
    }

    /// A local repository rule executed (PLAN-L2 update 1 §(a)): no taint
    /// of the analysis snapshot but a replay record; printed output still
    /// taints (v1, §(b)). `definition` (how a replay loads the rule) is
    /// only formed while a replay capture records; a definition that cannot
    /// be formed leaves the execution without a replay, which taints.
    #[allow(clippy::too_many_arguments)]
    fn record_local_execution(
        &self,
        canonical: &str,
        origin: crate::repository_publication::Origin,
        spec: &str,
        original_name: &str,
        definition: impl FnOnce() -> Result<crate::snapshot::replay::DefinitionSource, String>,
        rule: &repository_rule::RuleDefinition,
        definition_label: &Label,
        attributes: &BTreeMap<String, AttrValue>,
        root: &Path,
        execution: crate::repository_store::LocalExecution,
        observed: Option<LocalObservation>,
    ) {
        // Replayed, never a REPO (also when a link crossed into the tree
        // before this execution).
        crate::observed_fs::local_tree(root);
        let Some(observed) = observed else {
            return;
        };
        self.record_current_local(
            canonical,
            origin,
            spec,
            &rule.identity,
            root,
            &execution,
            observed.output.is_empty(),
        );
        if !observed.output.is_empty() {
            crate::observed_fs::taint(crate::observed_fs::Taint::LocalRepositoryOutput, || {
                format!("{canonical} ({} bytes)", observed.output.len())
            });
        }
        let Some(capture) = &self.state.replay else {
            return;
        };
        let Ok(source_cache) = self.source_cache_path() else {
            return;
        };
        let definition = match definition() {
            Ok(definition) => definition,
            Err(error) => {
                crate::observed_fs::taint(crate::observed_fs::Taint::ReplayMismatch, || {
                    format!("{canonical}: no replay record: {error}")
                });
                return;
            }
        };
        self.set_replay_context(capture, source_cache);
        capture.record(crate::snapshot::replay::ReplayRecord {
            canonical: canonical.to_owned(),
            original_name: original_name.to_owned(),
            definition,
            identity: rule.identity.clone(),
            definition_label: definition_label.clone(),
            attributes: attributes.clone(),
            root: root.to_path_buf(),
            execution,
            output: observed.output,
            environ_read: observed.environ_read,
            facilities: observed.facilities,
            elapsed: observed.elapsed,
        });
    }

    /// The BUILD-file globals and the BUILD-phase `.bzl` globals
    /// (crate::package), shared by every package of the invocation.
    pub(crate) fn build_phase_globals(
        &self,
    ) -> (
        starlark::environment::Globals,
        starlark::environment::Globals,
    ) {
        self.state
            .build_globals
            .get_or_init(|| {
                (
                    crate::package::build_file_globals(),
                    crate::package::bzl_globals(),
                )
            })
            .clone()
    }

    /// The invocation's cache of BUILD-phase `.bzl` modules (crate::loading).
    pub(crate) fn build_bzl_cache(&self) -> &crate::loading::BzlCache {
        &self.state.build_bzl
    }

    /// The invocation's cache of definition `.bzl` modules (crate::loading,
    /// W6).
    pub(crate) fn definition_bzl_cache(&self) -> &crate::loading::DefinitionBzlCache {
        &self.state.definition_bzl
    }

    /// Whether definition loads may share the definition `.bzl` cache: not
    /// while root and mapping results are pinned (a replaying set must
    /// fail on every unpinned lookup). While they are captured for the
    /// analysis snapshot's replay records the cache keeps each module's
    /// `root()`/`mapping()` lookups and a hit inside a replay scope repeats
    /// them (W6R; crate::snapshot::replay::lookups), so the pinned tables
    /// are the uncached loader's.
    pub(crate) fn definition_cache_allowed(&self) -> bool {
        self.state.pinned.is_none()
            // The uncached loader, for A/B checks of the cache.
            && std::env::var_os("BAZEL_RS_DEBUG_NO_DEFINITION_CACHE").is_none()
    }

    /// Repeat `lookups` of a definition module the definition `.bzl` cache
    /// serves, inside a replay scope (see [`Self::definition_cache_allowed`]):
    /// each pins what the module's first evaluation pinned. The lookups
    /// already happened in this invocation, so nothing is evaluated anew.
    pub(crate) fn repeat_lookups(&self, lookups: &[crate::snapshot::replay::Lookup]) {
        if self.capturing().is_none() {
            return;
        }
        for lookup in lookups {
            match lookup {
                crate::snapshot::replay::Lookup::Root(name) => {
                    let _ = self.root(name);
                }
                crate::snapshot::replay::Lookup::Mapping(name) => {
                    let _ = self.mapping(name);
                }
            }
        }
    }

    /// The module-phase `.bzl` globals (crate::package::module_bzl_globals),
    /// built once per repository set.
    pub(crate) fn module_globals(&self) -> &starlark::environment::Globals {
        self.state
            .module_globals
            .get_or_init(crate::package::module_bzl_globals)
    }

    /// The repository's ignored subdirectories (`IgnoredSubdirectoriesValue`),
    /// evaluated once per repository set like a Skyframe value. The lock is
    /// not held while computing: evaluation may resolve repositories.
    ///
    /// A loading worker may compute it first (W6 review F2 follow-up FU1):
    /// the miss demands the repository's root (REPO.bazel and
    /// `.bazelignore` are read there, `ignored::for_repository`), a hit
    /// demands nothing, and the coordinator's target-pattern expansion
    /// asks before it demands the root — never, when the pattern is
    /// filtered out. So a hit notes the root ([`Self::note_obtained`]):
    /// the sequential engine's lookup there is the miss that demands it,
    /// or a hit after one. A success or a cached REPO.bazel error alike
    /// (the root was obtained before it failed); a root whose demand
    /// failed has no filled slot to note.
    ///
    /// Likewise what the miss observed for the analysis snapshot is kept
    /// with the entry and replayed at every hit (W6R): into the hitting
    /// load unit, or the recording on the coordinator.
    ///
    /// A miss that raised a no-demand sentinel (a worker that may not
    /// obtain the root, e.g. a generated repository whose extension group
    /// is not prepared yet) or took an order-dependent link decision is
    /// that thread's answer only: it is returned, never cached, so the
    /// sequential engine's own miss demands (fetches) the root instead of
    /// hitting the worker's sentinel forever.
    pub fn ignored_subdirectories(&self, repository: &str) -> IgnoredResult {
        let cached = self
            .state
            .ignored
            .read()
            .map_err(|_| "ignored-subdirectories cache poisoned".to_owned())?
            .get(repository)
            .cloned();
        if let Some((result, observations)) = cached {
            self.note_obtained(repository);
            if crate::observed_fs::hook(crate::observed_fs::Hook::Ignored) {
                crate::observed_fs::replay_some(observations.as_ref());
            }
            return result;
        }
        let sentinels = crate::repository_demand::sentinels_raised();
        let order_dependent = crate::repository_demand::take_order_dependent();
        let (computed, observations) = crate::observed_fs::capture(|| {
            crate::ignored::for_repository(&Arc::new(self.clone()), repository).map(Arc::new)
        });
        let raised = crate::repository_demand::sentinels_raised() != sentinels;
        let order = crate::repository_demand::take_order_dependent();
        crate::repository_demand::restore_order_dependent(order_dependent || order);
        // A speculative extension preparation may read a root its commit
        // drops (another group's speculative preparation it used): what it
        // computed is never shared; nor what a repository speculation that
        // may use speculative preparations computed (cold-p7: it is no
        // load in flight for them, `eval_adopt_group`).
        if crate::extension_speculation::active()
            || (crate::repository_speculation::active() && eval_adopting())
            || raised
            || order
        {
            return computed;
        }
        self.state
            .ignored
            .write()
            .map_err(|_| "ignored-subdirectories cache poisoned".to_owned())?
            .entry(repository.to_owned())
            .or_insert((computed, observations))
            .0
            .clone()
    }

    /// Evaluated `REPO.bazel` `repo()` defaults for `repository`, memoized per
    /// invocation with its `observed_fs` observations replayed on every hit
    /// (same sentinel/speculation/eviction discipline as
    /// [`Self::ignored_subdirectories`]).
    pub(crate) fn repo_args(&self, repository: &str) -> RepoArgsResult {
        let cached = self
            .state
            .repo_args
            .read()
            .map_err(|_| "repo-args cache poisoned".to_owned())?
            .get(repository)
            .cloned();
        if let Some((result, observations)) = cached {
            self.note_obtained(repository);
            crate::observed_fs::replay_some(observations.as_ref());
            return result;
        }
        let sentinels = crate::repository_demand::sentinels_raised();
        let order_dependent = crate::repository_demand::take_order_dependent();
        let (computed, observations) = crate::observed_fs::capture(|| {
            crate::package::eval_repo_args(&Arc::new(self.clone()), repository).map(Arc::new)
        });
        let raised = crate::repository_demand::sentinels_raised() != sentinels;
        let order = crate::repository_demand::take_order_dependent();
        crate::repository_demand::restore_order_dependent(order_dependent || order);
        if crate::extension_speculation::active()
            || (crate::repository_speculation::active() && eval_adopting())
            || raised
            || order
        {
            return computed;
        }
        self.state
            .repo_args
            .write()
            .map_err(|_| "repo-args cache poisoned".to_owned())?
            .entry(repository.to_owned())
            .or_insert((computed, observations))
            .0
            .clone()
    }

    pub fn with_source_cache(self, cache: PathBuf) -> Self {
        Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            cache,
            self.state.environment.clone(),
            self.state.host.clone(),
            self.state.repository_downloads_enabled,
        )
    }

    /// Configure source acquisition, not registry metadata or Git execution.
    /// Verified completed trees and download blobs remain reusable when disabled.
    /// Like other configuration builders, this starts fresh demand memoization;
    /// the policy is deliberately absent from persistent content identities.
    pub fn with_repository_downloads_enabled(self, enabled: bool) -> Self {
        Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            self.state.source_cache.clone(),
            self.state.environment.clone(),
            self.state.host.clone(),
            enabled,
        )
    }

    /// Use this fixed repository environment (the client environment with
    /// `--repo_env` applied, crate::repo_env) instead of reading the process
    /// environment. Like other configuration builders, this starts fresh
    /// demand memoization.
    pub fn with_repository_environment(
        self,
        environment: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    ) -> Self {
        Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            self.state.source_cache.clone(),
            Arc::new(crate::repository_environment::Snapshot::with_reader(
                Arc::new(crate::repository_environment::FixedReader::new(environment)),
            )),
            self.state.host.clone(),
            self.state.repository_downloads_enabled,
        )
    }

    pub fn repository_downloads_enabled(&self) -> bool {
        self.state.repository_downloads_enabled
    }

    /// Whether the genuine built-in profile (`--experimental-builtin-modules`)
    /// provides `@bazel_tools` and the builtin module closure.
    pub(crate) fn has_builtin_modules(&self) -> bool {
        self.state.options.builtin_profile == module_graph::BuiltinProfile::Bazel93Builtins
    }

    /// Make the repository directory `external/bazel_tools` the embedded
    /// `@bazel_tools` tree before a repository rule runs, as genuine's
    /// `<output_base>/external/bazel_tools` (a link to the install base's
    /// `embedded_tools`): a rule's relative `../bazel_tools/...` — `~/code`'s
    /// `--repo_env=JAVA_HOME=../bazel_tools/jdk`, which rules_jvm_external's
    /// coursier resolves as `rctx.path(JAVA_HOME + "/bin/java")` — finds
    /// the bundled JDK (docs/REPOSITORY_SLOTS.md, "The bazel_tools slot").
    /// A slot already linking the current bundle's tree is left as is
    /// without demanding the repository (a speculation worker never
    /// demands then); otherwise `@bazel_tools` is demanded (the no-demand
    /// sentinel is returned) and the slot bound, best effort: any other
    /// failure leaves the slot as it was.
    pub(crate) fn bind_builtin_tools_slot(&self) -> Result<(), String> {
        if !self.has_builtin_modules() {
            return Ok(());
        }
        let (Ok(identity), Ok(store)) = (
            crate::builtin_tools::bundle_identity(),
            self.source_cache_path(),
        ) else {
            return Ok(());
        };
        let slot = crate::repository_slots::slot_path(store, "bazel_tools");
        let relative = crate::repository_slots::builtin_link_target(&identity);
        // snapshot-unrecorded: slot maintenance on the raw filesystem; a slot is never an input (docs/REPOSITORY_SLOTS.md)
        let linked = std::fs::read_link(&slot).is_ok_and(|target| target == relative);
        // snapshot-unrecorded: slot maintenance on the raw filesystem; a slot is never an input (docs/REPOSITORY_SLOTS.md)
        if linked && std::fs::metadata(&slot).is_ok_and(|metadata| metadata.is_dir()) {
            return Ok(());
        }
        let root = match self.root("bazel_tools") {
            Ok(root) => root.to_path_buf(),
            Err(error) if crate::repository_demand::is_needs_repository(&error) => {
                return Err(error);
            }
            Err(_) => return Ok(()),
        };
        // The builtin cache is `<store>/builtins` (Self::external_root):
        // the link is relative like an ordinary slot's, absolute otherwise.
        // snapshot-unrecorded: only spells the slot's link (relative or absolute), never an input
        let in_store = std::fs::canonicalize(store.join("builtins/trees"))
            .is_ok_and(|trees| root.parent() == Some(trees.as_path()))
            && root.file_name() == Some(std::ffi::OsStr::new(&identity));
        let target = if in_store { relative } else { root };
        let _ = crate::repository_slots::bind_to(store, "bazel_tools", &target);
        Ok(())
    }

    /// `--incompatible_disable_starlark_host_transitions` (ResolverOptions).
    pub(crate) fn disable_starlark_host_transitions(&self) -> bool {
        self.state.options.disable_starlark_host_transitions
    }

    /// `--noincompatible_disallow_empty_glob` (ResolverOptions).
    pub(crate) fn allow_empty_glob(&self) -> bool {
        self.state.options.allow_empty_glob
    }

    /// `--incompatible_config_setting_private_default_visibility`
    /// (ResolverOptions).
    pub(crate) fn config_setting_private_default_visibility(&self) -> bool {
        self.state.options.config_setting_private_default_visibility
    }

    /// `--incompatible_no_implicit_file_export` (ResolverOptions).
    pub(crate) fn no_implicit_file_export(&self) -> bool {
        self.state.options.no_implicit_file_export
    }

    /// The Java Starlark semantics options (ResolverOptions::java_semantics).
    pub(crate) fn java_semantics(&self) -> crate::module_graph::JavaSemantics {
        self.state.options.java_semantics
    }

    pub(crate) fn environment(&self) -> &crate::repository_environment::Snapshot {
        &self.state.environment
    }

    pub(crate) fn host(&self) -> Result<Arc<crate::host_os::HostMetadata>, String> {
        self.state.host.get()
    }

    #[cfg(test)]
    fn with_host(self, host: Result<Arc<crate::host_os::HostMetadata>, String>) -> Self {
        // Never rewrite prepared handles or root/environment memoized values.
        Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            self.state.source_cache.clone(),
            self.state.environment.clone(),
            Arc::new(crate::host_os::HostSnapshot::fixture(host)),
            self.state.repository_downloads_enabled,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_environment_reader(
        self,
        reader: Arc<dyn crate::repository_environment::EnvironmentReader>,
    ) -> Self {
        Self::configured_environment(
            self.state.root.clone(),
            self.state.options.clone(),
            self.state.source_cache.clone(),
            Arc::new(crate::repository_environment::Snapshot::with_reader(reader)),
            self.state.host.clone(),
            self.state.repository_downloads_enabled,
        )
    }

    /// Library-relative cache paths are workspace-relative. The CLI resolves
    /// its cwd-relative option before constructing this set. Both discovery
    /// and later repository access must reuse this exact absolute path.
    pub(crate) fn source_cache_path(&self) -> Result<&Path, String> {
        self.state
            .absolute_source_cache
            .get_or_init(|| {
                if self.state.source_cache.is_absolute() {
                    Ok(self.state.source_cache.clone())
                } else {
                    crate::observed_fs::canonicalize(&self.state.root)
                        .map(|root| root.join(&self.state.source_cache))
                        .map_err(|e| {
                            format!(
                                "cannot resolve repository cache workspace {}: {e}",
                                self.state.root.display()
                            )
                        })
                }
            })
            .as_ref()
            .map(PathBuf::as_path)
            .map_err(Clone::clone)
    }

    pub fn main_root(&self) -> &Path {
        &self.state.root
    }

    fn root_module(&self) -> Result<&module_graph::RootModuleSnapshot, String> {
        if self.pinned_tables().is_some() {
            return Err(format!("the root MODULE.bazel is {NOT_PINNED}"));
        }
        self.state
            .root_module
            .get_or_init(|| {
                module_graph::read_root_module(&self.state.root, &self.state.options)
                    .inspect_err(|error| crate::exit_code::note_module_failure(error))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Record an optional root MODULE without resolving dependencies or loading
    /// repository/extension definitions. Later graph demand reuses this record,
    /// including cached absence or evaluation errors. Source-profile restrictions
    /// remain deferred to the repository demand paths that enforce them.
    pub fn validate_root_module(&self) -> Result<(), String> {
        self.state.options.validate_registries()?;
        self.root_module().map(|_| ()).map_err(|error| {
            // A root-module failure without an event reaches query/build as
            // RepositoryMappingResolutionException
            // (skyframe/RepositoryMappingValue.java:158-171).
            if error.starts_with(crate::module_graph::UNUSED_ISOLATED_USAGE)
                || crate::bzlmod::is_include_failure(&error)
            {
                format!("Error computing the main repository mapping: {error}")
            } else {
                error
            }
        })
    }

    /// Read-only proof of a batch of non-local publication hints. Groups share
    /// one fresh preparation cache, which (including all Starlark heaps) is
    /// released before return. Nothing is bound, published, refreshed or
    /// recorded into the calling analysis. A failure is a conservative miss.
    ///
    /// Current module metadata is read locally or from current-lock-checksummed
    /// CAS only. Source roots must be current live local roots or verified existing
    /// registry/Git/builtin publications. Generated producers require their own
    /// receipt and recursive current proof before loading. Absolute runtime paths,
    /// local rules and diagnostic-producing preparations remain unsupported.
    pub fn prove_publications(
        &self,
        receipts: &[crate::repository_publication::Receipt],
    ) -> Option<Vec<ProvedPublication>> {
        crate::observed_fs::record_private(|| self.prove_publications_current(receipts)).0
    }

    /// Only used inside a private recording by candidate acceptance. The
    /// public inspection API discards these observations instead.
    pub(crate) fn prove_publications_current(
        &self,
        receipts: &[crate::repository_publication::Receipt],
    ) -> Option<Vec<ProvedPublication>> {
        (|| {
            let notes = crate::ui::PrivateNotes::new();
            let mut options = self.state.options.clone();
            options.registry_session = options
                .registry_session
                .for_publication_proof(self.main_root(), self.source_cache_path().ok()?)
                .ok()?;
            let mut proof = Self::configured_environment(
                self.state.root.clone(),
                options,
                self.state.source_cache.clone(),
                Arc::new(self.state.environment.fresh()),
                self.state.host.clone(),
                false,
            );
            let state = Arc::get_mut(&mut proof.state)?;
            state.publication_proof = true;
            state.proof_receipts = receipts
                .iter()
                .map(|receipt| (receipt.canonical.clone(), receipt.clone()))
                .collect();
            state.proof_locals = self.state.proof_locals.clone();
            state.phase_diagnostics_agreed = self.state.phase_diagnostics_agreed;
            state.replay = None;
            proof.validate_root_module().ok()?;
            proof.root_module().ok()?.module_file()?;
            let workspace = crate::observed_fs::canonicalize(proof.main_root()).ok()?;
            let cache = proof.source_cache_path().ok()?;
            let mut proved = Vec::with_capacity(receipts.len());
            for receipt in receipts {
                let current = proof.prepare_publication_spec(&receipt.canonical).ok()?;
                if current.origin != receipt.origin || current.key != receipt.spec {
                    return None;
                }
                let candidate = crate::repository_store::probe_candidate(
                    cache,
                    receipt,
                    &workspace,
                    |tree, recorded| {
                        crate::repository_warm::unchanged_for_proof(
                            &proof, &workspace, tree, recorded,
                        )
                    },
                )?;
                proved.push(ProvedPublication {
                    receipt: candidate.receipt().clone(),
                });
            }
            (self.state.phase_diagnostics_agreed || !notes.emitted()).then_some(proved)
        })()
    }

    /// Recursively prove a derived definition/runtime root before loading any
    /// file from it. DemandSlot's existing depth/cycle checks bound recursion.
    /// A graph must supply its producer receipt; mere root existence is never
    /// enough. No normal materializer, speculative worker or binder is called.
    fn proof_generated_root(&self, canonical: &str) -> Result<&Path, String> {
        if let Some(local) = self.state.proof_locals.get(canonical) {
            local.validate(self.source_cache_path()?)?;
            let spec = self.prepare_spec(canonical, true)?;
            if spec.origin != local.origin || spec.key != local.spec {
                return Err(format!(
                    "current local producer @@{canonical} changed recipe"
                ));
            }
            crate::observed_fs::proof_repository_tree(
                "direct",
                &local.spec,
                &local.root,
                &self
                    .source_cache_path()?
                    .join("direct/manifests")
                    .join(format!("{}.json", local.execution.identity)),
            );
            return Ok(&local.root);
        }
        let runtime = self.direct_runtime()?;
        let slot = if let Some(slot) = runtime.roots.get(canonical) {
            slot
        } else {
            &self.ordinary_repository(canonical)?.1.root
        };
        slot.get_or_try_init(
            self.state.runtime_id,
            &format!("proof:repository:{canonical}"),
            || {
                let receipt = self.state.proof_receipts.get(canonical).ok_or_else(|| {
                    format!("no current-proof receipt for generated producer @@{canonical}")
                })?;
                let current = self.prepare_publication_spec(canonical)?;
                if current.origin != receipt.origin || current.key != receipt.spec {
                    return Err(format!(
                        "generated producer @@{canonical} changed specification"
                    ));
                }
                let workspace = crate::observed_fs::canonicalize(self.main_root())
                    .map_err(|e| e.to_string())?;
                let cache = self.source_cache_path()?;
                crate::repository_store::probe_candidate(
                    cache,
                    receipt,
                    &workspace,
                    |tree, recorded| {
                        crate::repository_warm::unchanged_for_proof(
                            self, &workspace, tree, recorded,
                        )
                    },
                )
                .ok_or_else(|| {
                    format!("generated producer @@{canonical} has no current publication proof")
                })?;
                let root = receipt.root(cache);
                let manifest = cache
                    .join("direct/manifests")
                    .join(format!("{}.json", receipt.publication));
                crate::observed_fs::proof_repository_tree(
                    "direct",
                    &receipt.spec,
                    &root,
                    &manifest,
                );
                Ok(root)
            },
        )
        .map(PathBuf::as_path)
    }

    fn prepare_publication_spec(&self, canonical: &str) -> Result<CurrentSpec, String> {
        self.prepare_spec(canonical, false)
    }

    fn prepare_spec(&self, canonical: &str, local: bool) -> Result<CurrentSpec, String> {
        use crate::repository_publication::Origin;
        if !self.state.publication_proof {
            return Err("current publication specs require isolated proof preparation".into());
        }
        validate_repository_name(canonical)?;
        let runtime = self.direct_runtime()?;
        if let Some(entry) = runtime.catalog.repositories.get(canonical) {
            let group = &runtime.catalog.groups[&entry.group_id];
            let prepared = self.prepare_direct_group(&entry.group_id)?;
            if prepared.definition.local != local {
                return Err("local repository rules cannot prove non-local selection".into());
            }
            return Ok(CurrentSpec {
                origin: Origin::DirectV2,
                key: self.direct_spec_key(
                    prepared,
                    group,
                    &prepared.attributes[entry.declaration_index],
                )?,
            });
        }
        let (prepared, repository) = self.ordinary_repository(canonical)?;
        if repository.definition.local != local {
            return Err("local repository rules cannot prove non-local selection".into());
        }
        Ok(CurrentSpec {
            origin: Origin::ExtensionV3,
            key: prepared.spec_key(self, repository)?,
        })
    }

    /// The Bzlmod module associated with a repository, for native
    /// `module_name()`/`module_version()` (packages/StarlarkNativeModule.java:669-683,
    /// skyframe/RepositoryMappingFunction.java:100-159). Module-extension repos
    /// report their hosting module in Bazel; that association is not modeled.
    /// ModuleKey.toDisplayString (bazel/bzlmod/ModuleKey.java:70-76) of the
    /// module owning canonical repository `repository`: `root module` or
    /// `module 'NAME@VERSION'` (`_` for an empty key version).
    pub(crate) fn module_display(&self, repository: &str) -> String {
        if repository.is_empty() {
            return "root module".to_owned();
        }
        match self
            .resolve_graph()
            .ok()
            .and_then(|graph| graph.modules.get(repository))
        {
            Some(module) => format!(
                "module '{}@{}'",
                module.name,
                if module.version.is_empty() {
                    "_"
                } else {
                    module.version.as_str()
                }
            ),
            None => format!("module '@@{repository}'"),
        }
    }

    pub(crate) fn associated_module(&self, repository: &str) -> Result<(String, String), String> {
        if repository.is_empty() {
            return self.root_module()?.identity();
        }
        let graph = self.resolve_graph()?;
        if let Some(module) = graph.modules.get(repository) {
            // Module.getVersion is the module() declaration (InterimModule
            // keeps it for non-registry overrides, whose key version is
            // empty; ModuleFileFunction.java:274-279 forces equality otherwise).
            let version = match &module.module.module {
                Some(info) => crate::module_graph::normalize_declared_version(&info.version)?,
                None => module.version.clone(),
            };
            return Ok((module.name.clone(), version));
        }
        Err(format!(
            "module_name()/module_version() in repository @@{repository}: the associated module of a non-module (extension or direct) repository is not implemented by the native profile"
        ))
    }

    /// `register_toolchains` patterns with the repository they are parsed
    /// in, in RegisteredToolchainsFunction order
    /// (skyframe/toolchains/RegisteredToolchainsFunction.java:96-104, 149-172):
    /// the modules of the dependency graph in breadth-first order (root
    /// first). Non-root dev registrations are dropped, and the root's under
    /// --ignore_dev_dependency (bazel/bzlmod/ModuleFileGlobals.java:390-411).
    /// The module graph is resolved when the root module has dependencies.
    pub(crate) fn toolchain_registrations(&self) -> Result<Vec<(String, Vec<String>)>, String> {
        let root = self.root_module()?;
        self.registrations(root, crate::bzlmod::RegistrationKind::Toolchains)
    }

    /// `register_execution_platforms` patterns with the repository they are
    /// parsed in, in RegisteredExecutionPlatformsFunction.getBzlmodExecution-
    /// Platforms order (skyframe/toolchains/RegisteredExecutionPlatforms-
    /// Function.java:165-189: the dependency graph's modules, root first, each
    /// with its own repository mapping); dev registrations as for toolchains.
    /// Every rule resolving its execution platform asks: a workspace without
    /// a readable root module (whose failure the build reports where it
    /// needs the module) registers none. The other modules' registrations
    /// need the module graph: resolved when `resolve` (a rule that resolves
    /// toolchains, which resolves it anyway), else only read when it has
    /// already been resolved (the native lazy profile: a main-repository-only
    /// build never resolves it). The flag: whether the list is complete.
    pub(crate) fn execution_platform_registrations(
        &self,
        resolve: bool,
    ) -> Result<(Registrations, bool), String> {
        let Ok(root) = self.root_module() else {
            return Ok((Vec::new(), true));
        };
        let complete = resolve
            || root
                .module_file()
                .is_none_or(|module| module.effective_dependencies().next().is_none())
            || matches!(self.state.resolved.get(), Some(Ok(_)));
        if !complete {
            let mut found = self.registrations_of(
                root,
                crate::bzlmod::RegistrationKind::ExecutionPlatforms,
                false,
            )?;
            found.retain(|(repository, _)| repository.is_empty());
            return Ok((found, false));
        }
        Ok((
            self.registrations(root, crate::bzlmod::RegistrationKind::ExecutionPlatforms)?,
            true,
        ))
    }

    fn registrations(
        &self,
        root: &module_graph::RootModuleSnapshot,
        kind: crate::bzlmod::RegistrationKind,
    ) -> Result<Vec<(String, Vec<String>)>, String> {
        self.registrations_of(root, kind, true)
    }

    /// The root module's registrations of `kind`, then (with `graph`) the
    /// other modules' in breadth-first order.
    fn registrations_of(
        &self,
        root: &module_graph::RootModuleSnapshot,
        kind: crate::bzlmod::RegistrationKind,
        graph: bool,
    ) -> Result<Vec<(String, Vec<String>)>, String> {
        let ignore_dev = self.state.options.ignore_dev_dependencies;
        let mut found = Vec::new();
        let Some(module) = root.module_file() else {
            return Ok(found);
        };
        for registration in &module.registrations {
            if registration.kind == kind && !(ignore_dev && registration.dev_dependency) {
                found.push((String::new(), registration.labels.clone()));
            }
        }
        if !graph || module.effective_dependencies().next().is_none() {
            return Ok(found);
        }
        for module in self.resolve_graph()?.modules_in_bfs_order() {
            for registration in &module.module.registrations {
                if registration.kind == kind && !registration.dev_dependency {
                    found.push((module.canonical_name.clone(), registration.labels.clone()));
                }
            }
        }
        Ok(found)
    }

    /// The main repository mapping Bazel computes before a command that
    /// loads packages does anything else (RepositoryMappingFunction, through
    /// BazelDepGraphFunction's module resolution), as far as its
    /// `--check_direct_dependencies` check goes (B118/B119, genuine 9.3.1:
    /// tests/fixtures/compatibility_level_warning `*_mainonly*`): the root
    /// module's direct dependencies against the resolved graph, warned about
    /// (or failing the command, `Error computing the main repository
    /// mapping: Direct dependency check failed.`) also when nothing the
    /// command loads names another module's repository. Native resolves the
    /// graph lazily otherwise; a check that is off or a root module without
    /// dependencies has nothing to check and keeps it lazy, and so does a
    /// pinned (replaying) set. So does a warning-only check whose resolution
    /// would fetch remote registry files without a lockfile
    /// (`remote_without_lockfile`): the lazy native profile leaves those
    /// downloads to a command that needs the graph (NATIVE_BOUNDARY,
    /// docs/REGISTRY_LOCKFILE.md). Any other resolution failure stays the
    /// lazy demand's too: reported by the command that needs the graph,
    /// never here (a query of the main repository still succeeds beside a
    /// dependency no registry has, NATIVE_BOUNDARY: tests/repositories.rs,
    /// tests/root_module_validation.rs).
    pub fn check_root_direct_deps(&self, remote_without_lockfile: bool) -> Result<(), String> {
        let mode = self.state.options.check_direct_dependencies;
        if self.pinned_tables().is_some()
            || mode == module_graph::CheckDirectDeps::Off
            || (remote_without_lockfile && mode == module_graph::CheckDirectDeps::Warning)
        {
            return Ok(());
        }
        let root = self.root_module()?;
        if root
            .module_file()
            .is_none_or(|module| module.effective_dependencies().next().is_none())
        {
            return Ok(());
        }
        match self.resolve_graph() {
            Err(error) if error == module_graph::DIRECT_DEPS_CHECK_FAILED => {
                Err(main_repository_mapping_error(error))
            }
            _ => Ok(()),
        }
    }

    /// Whether module resolution already ran and succeeded in this
    /// invocation (without starting it).
    pub fn graph_resolved(&self) -> bool {
        self.state.resolved.get().is_some_and(Result::is_ok)
    }

    pub fn resolve_graph(&self) -> Result<&ResolvedGraph, String> {
        if self.pinned_tables().is_some() {
            return Err(format!("the module graph is {NOT_PINNED}"));
        }
        self.state
            .resolved
            .get_or_init(|| {
                let _span = crate::timeline::span("resolve", || "module graph".to_owned());
                self.state.options.validate_registries()?;
                module_graph::resolve_from_root_snapshot(
                    self.root_module()?,
                    &self.state.options,
                    self.source_cache_path()?,
                )
                .inspect_err(|error| crate::exit_code::note_module_failure(error))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// `fetch --repo` (RepositoryFetcher.getRepositoryName): the canonical
    /// name `text` (`@apparent` through the main repository mapping,
    /// `@@canonical` as is) names. `Err`: the invalid-name detail (Bazel's
    /// `Invalid repo name: ...`); `Ok(Err(..))`: the repository's failure
    /// (RepositoryFetchFunction's `No repository visible as '@X' from main
    /// repository`, `Repository '@@X' is not defined`).
    pub fn fetch_repository_name(&self, text: &str) -> Result<Result<String, String>, String> {
        let canonical = if let Some(canonical) = text.strip_prefix("@@") {
            crate::label::validate_repository_name(canonical)?;
            canonical.to_owned()
        } else if let Some(apparent) = text.strip_prefix('@') {
            // RepositoryName.VALID_USER_PROVIDED_NAME.
            if !apparent
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
                || !apparent
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(format!(
                    "invalid user-provided repo name '{apparent}': valid names may contain only A-Z, a-z, 0-9, '-', '_', '.', and must start with a letter or a number"
                ));
            }
            match self.mapping("")?.get(apparent) {
                Some(canonical) => canonical.clone(),
                None => {
                    return Ok(Err(format!(
                        "No repository visible as '@{apparent}' from main repository"
                    )));
                }
            }
        } else {
            return Err(
                "The repo value has to be either apparent '@repo' or canonical '@@repo' repo name"
                    .to_owned(),
            );
        };
        if !self.repository_defined(&canonical)? {
            return Ok(Err(format!("Repository '@@{canonical}' is not defined")));
        }
        Ok(Ok(canonical))
    }

    /// Whether the canonical repository `canonical` exists: the main
    /// repository, a selected module, a `use_repo_rule` repository or a
    /// repository generated by its module extension (which this evaluates,
    /// like RepositoryFetchFunction's repository definition lookup).
    pub fn repository_defined(&self, canonical: &str) -> Result<bool, String> {
        if canonical.is_empty() || self.resolve_graph()?.modules.contains_key(canonical) {
            return Ok(true);
        }
        let runtime = self.direct_runtime()?;
        if runtime.catalog.repositories.contains_key(canonical) {
            return Ok(true);
        }
        let Some((prefix, name)) = canonical.rsplit_once('+') else {
            return Ok(false);
        };
        let Some(id) = runtime.catalog.ordinary_routes.get(prefix) else {
            return Ok(false);
        };
        Ok(self
            .prepare_ordinary_group(id)?
            .repositories
            .contains_key(name))
    }

    /// `fetch --all` / `fetch --configure` (BazelFetchAllFunction): every
    /// repository of the resolved module graph except the main one, then
    /// every repository of every module extension (each extension is
    /// evaluated or reused from the lockfile); with `configure` only the
    /// repositories of repository rules declared `configure = True`.
    pub fn all_repository_names(&self, configure: bool) -> Result<Vec<String>, String> {
        let graph = self.resolve_graph()?;
        let mut names: Vec<String> = Vec::new();
        if !configure {
            names.extend(
                graph
                    .modules
                    .keys()
                    .filter(|name| !name.is_empty())
                    .cloned(),
            );
        }
        let runtime = self.direct_runtime()?;
        for (canonical, entry) in &runtime.catalog.repositories {
            if !configure
                || self
                    .prepare_direct_group(&entry.group_id)?
                    .definition
                    .configure
            {
                names.push(canonical.clone());
            }
        }
        for id in runtime.catalog.ordinary_groups.keys() {
            let prepared = self.prepare_ordinary_group(id)?;
            for repository in prepared.repositories.values() {
                if !configure || repository.definition.configure {
                    names.push(repository.canonical_name.clone());
                }
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        names.retain(|name| seen.insert(name.clone()));
        Ok(names)
    }

    /// `mod` (ModCommand, BazelModuleInspectorFunction.computExtensionRepos):
    /// the internal names of the repositories the ordinary module extension
    /// `label%symbol` generates (SingleExtensionValue.generatedRepoSpecs, in
    /// name order), evaluating it or reusing its lockfile entry; `None` when
    /// no module uses it.
    pub fn extension_repository_names(
        &self,
        label: &Label,
        symbol: &str,
    ) -> Result<Option<Vec<String>>, String> {
        let runtime = self.direct_runtime()?;
        let Some((id, _)) = runtime
            .catalog
            .ordinary_groups
            .iter()
            .find(|(_, group)| group.label == *label && group.symbol == symbol)
        else {
            return Ok(None);
        };
        Ok(Some(
            self.prepare_ordinary_group(id)?
                .repositories
                .keys()
                .cloned()
                .collect(),
        ))
    }

    /// `mod show_repo` (RepoDefinitionFunction steps 4 and the innate
    /// extensions): the definition of a repository a module extension or a
    /// `use_repo_rule` declaration generates; `None` for any other name.
    pub fn generated_repository_definition(
        &self,
        canonical: &str,
    ) -> Result<Option<RepositoryDefinition>, String> {
        let rule = |identity: &str| -> Result<(String, String), String> {
            let id = crate::lockfile_extensions::repo_rule_id(identity)?;
            let (label, name) = id
                .rsplit_once('%')
                .ok_or_else(|| format!("invalid repository rule identity {identity:?}"))?;
            Ok((label.to_owned(), name.to_owned()))
        };
        let runtime = self.direct_runtime()?;
        if let Some(entry) = runtime.catalog.repositories.get(canonical) {
            let group = &runtime.catalog.groups[&entry.group_id];
            let declaration = &group.declarations[entry.declaration_index];
            let prepared = self.prepare_direct_group(&entry.group_id)?;
            let (rule_bzl, rule_name) = rule(&prepared.definition.identity)?;
            let values = &prepared.attributes[entry.declaration_index];
            // The declaration's keyword arguments in call order.
            let order =
                self.direct_attribute_order(&group.owner, &group.raw_identity, &declaration.name);
            let attributes = order
                .iter()
                .filter(|name| {
                    !crate::lockfile_extensions::LEGACY_BUILTIN_ATTRIBUTES.contains(&name.as_str())
                        && !declaration
                            .attributes
                            .get(name.as_str())
                            .is_none_or(serde_json::Value::is_null)
                })
                .filter_map(|name| values.get(name).map(|value| (name.clone(), value.clone())))
                .collect();
            return Ok(Some(RepositoryDefinition {
                rule_bzl,
                rule_name,
                name: canonical.to_owned(),
                original_name: Some(declaration.name.clone()),
                attributes,
            }));
        }
        let Some((prefix, internal)) = canonical.rsplit_once('+') else {
            return Ok(None);
        };
        let Some(id) = runtime.catalog.ordinary_routes.get(prefix) else {
            return Ok(None);
        };
        let prepared = self.prepare_ordinary_group(id)?;
        let Some(repository) = prepared.repositories.get(internal) else {
            return Ok(None);
        };
        let (rule_bzl, rule_name) = rule(&repository.definition.identity)?;
        Ok(Some(RepositoryDefinition {
            rule_bzl,
            rule_name,
            name: canonical.to_owned(),
            original_name: Some(repository.original_name.clone()),
            attributes: repository
                .explicit
                .iter()
                .filter_map(|name| {
                    repository
                        .attributes
                        .get(name)
                        .map(|value| (name.clone(), value.clone()))
                })
                .collect(),
        }))
    }

    /// `mod show_repo` (RepoDefinitionFunction steps 0-3): the definition of
    /// the repository of the selected module `canonical` — `@bazel_tools` is
    /// the embedded built-in (a RepoOverride at its directory), a
    /// non-registry override its RepoSpec, a registry module the RepoSpec
    /// IndexRegistry.getRepoSpec builds from its source.json. `None` for any
    /// other name.
    pub fn module_repository_definition(
        &self,
        canonical: &str,
    ) -> Result<Option<RepoDefinitionValue>, String> {
        use crate::custom_rule::AttrValue as V;
        let graph = self.resolve_graph()?;
        let Some(module) = graph.modules.get(canonical) else {
            return Ok(None);
        };
        let found = |rule_bzl: &str, rule_name: &str, attributes: Vec<(&str, V)>| {
            Ok(Some(RepoDefinitionValue::Found(RepositoryDefinition {
                rule_bzl: rule_bzl.to_owned(),
                rule_name: rule_name.to_owned(),
                name: canonical.to_owned(),
                original_name: None,
                attributes: attributes
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value))
                    .collect(),
            })))
        };
        const LOCAL: &str = "@@bazel_tools//tools/build_defs/repo:local.bzl";
        const GIT: &str = "@@bazel_tools//tools/build_defs/repo:git.bzl";
        const HTTP: &str = "@@bazel_tools//tools/build_defs/repo:http.bzl";
        let overrides = if self.state.options.ignore_dev_dependencies {
            None
        } else {
            graph.root.overrides.get(&module.name)
        };
        match (&module.source, overrides) {
            (ModuleSource::Embedded(_), _) => {
                let root = self.root(canonical)?;
                Ok(Some(RepoDefinitionValue::Override(
                    root.display().to_string(),
                )))
            }
            (_, Some(crate::bzlmod::ModuleOverride::LocalPath { path })) => found(
                LOCAL,
                "local_repository",
                vec![("path", V::String(path.clone()))],
            ),
            (
                _,
                Some(crate::bzlmod::ModuleOverride::Git {
                    remote,
                    commit,
                    tag,
                    branch,
                    init_submodules,
                    strip_prefix,
                    ..
                }),
            ) => {
                let mut attributes = vec![("remote", V::String(remote.clone()))];
                for (name, value) in [
                    ("commit", commit),
                    ("tag", tag),
                    ("branch", branch),
                    ("strip_prefix", strip_prefix),
                ] {
                    if !value.is_empty() {
                        attributes.push((name, V::String(value.clone())));
                    }
                }
                if *init_submodules {
                    attributes.push(("init_submodules", V::Bool(true)));
                }
                found(GIT, "git_repository", attributes)
            }
            (
                ModuleSource::Registry {
                    registry,
                    name,
                    version,
                    module_file,
                    ..
                },
                _,
            ) => {
                let access = &self.state.options.registry_session;
                let relative = format!("modules/{name}/{version}/source.json");
                let source = access.read_object(registry, &relative)?.ok_or_else(|| {
                    format!(
                        "Module {name}@{version}'s source.json not found in registry {}",
                        access.registry_display(registry)
                    )
                })?;
                let text = |key: &str| {
                    source
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                };
                let string_map = |key: &str| -> Vec<(String, String)> {
                    source
                        .get(key)
                        .and_then(serde_json::Value::as_object)
                        .map(|map| {
                            map.iter()
                                .map(|(k, v)| {
                                    (k.clone(), v.as_str().unwrap_or_default().to_owned())
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let base = access.registry_display(registry);
                let construct = |segments: &[&str]| {
                    let mut url = base.clone();
                    for segment in segments {
                        if !url.ends_with('/') && !segment.starts_with('/') {
                            url.push('/');
                        }
                        url.push_str(segment);
                    }
                    url
                };
                let registry_config = access.read_object(registry, "bazel_registry.json")?;
                match text("type").as_deref().unwrap_or("archive") {
                    "local_path" => {
                        let path = text("path").unwrap_or_default();
                        let path = if path.starts_with('/') {
                            path
                        } else {
                            let module_base = registry_config
                                .as_ref()
                                .and_then(|config| config.get("module_base_path"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let joined = format!("{module_base}/{path}");
                            if module_base.starts_with('/') {
                                joined
                            } else {
                                match registry.local_path() {
                                    Some(local) => format!("{}/{joined}", local.display()),
                                    None => {
                                        return Err(format!(
                                            "Provided non local registry for module {name}@{version}"
                                        ));
                                    }
                                }
                            }
                        };
                        found(
                            LOCAL,
                            "local_repository",
                            vec![("path", V::String(normalize_path_fragment(&path)))],
                        )
                    }
                    kind @ ("archive" | "git_repository") => {
                        let module_file_url =
                            construct(&["modules", name, version, "MODULE.bazel"]);
                        let module_file_integrity = {
                            use base64::Engine as _;
                            use sha2::Digest as _;
                            format!(
                                "sha256-{}",
                                base64::engine::general_purpose::STANDARD
                                    .encode(sha2::Sha256::digest(module_file))
                            )
                        };
                        let patches: Vec<(String, String)> = string_map("patches")
                            .into_iter()
                            .map(|(file, integrity)| {
                                (
                                    construct(&["modules", name, version, "patches", &file]),
                                    integrity,
                                )
                            })
                            .collect();
                        let patch_strip = source
                            .get("patch_strip")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0) as i32;
                        if kind == "git_repository" {
                            let mut attributes = Vec::new();
                            for key in ["remote", "commit", "shallow_since", "tag"] {
                                if let Some(value) = text(key).filter(|value| !value.is_empty()) {
                                    attributes.push((key, V::String(value)));
                                }
                            }
                            let submodules = source
                                .get("init_submodules")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            attributes.push(("init_submodules", V::Bool(submodules)));
                            attributes.push(("recursive_init_submodules", V::Bool(submodules)));
                            attributes.push((
                                "verbose",
                                V::Bool(
                                    source
                                        .get("verbose")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                ),
                            ));
                            if let Some(value) =
                                text("strip_prefix").filter(|value| !value.is_empty())
                            {
                                attributes.push(("strip_prefix", V::String(value)));
                            }
                            attributes.push((
                                "remote_module_file_urls",
                                V::Strings(vec![module_file_url]),
                            ));
                            attributes.push((
                                "remote_module_file_integrity",
                                V::String(module_file_integrity),
                            ));
                            attributes.push(("remote_patches", V::StringDict(patches)));
                            attributes.push(("remote_patch_strip", V::Int(patch_strip)));
                            return found(GIT, "git_repository", attributes);
                        }
                        let url = text("url").ok_or_else(|| {
                            format!("Missing source URL for module {name}@{version}")
                        })?;
                        let integrity = text("integrity").ok_or_else(|| {
                            format!("Missing integrity for module {name}@{version}")
                        })?;
                        let mut urls = Vec::new();
                        // `--module_mirrors` first (IndexRegistry.java:463-470).
                        let mirrors = crate::download_options::archive_mirrors(
                            registry,
                            &registry_config
                                .as_ref()
                                .and_then(|config| config.get("mirrors"))
                                .and_then(serde_json::Value::as_array)
                                .map(|mirrors| {
                                    mirrors
                                        .iter()
                                        .filter_map(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default(),
                        );
                        let (authority, path_and_query) = url
                            .split_once("://")
                            .map(|(_, rest)| {
                                rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p))
                            })
                            .unwrap_or(("", ""));
                        for mirror in &mirrors {
                            let mut mirrored = mirror.clone();
                            for segment in [authority, &format!("/{path_and_query}")] {
                                if !mirrored.ends_with('/') && !segment.starts_with('/') {
                                    mirrored.push('/');
                                }
                                mirrored.push_str(segment);
                            }
                            urls.push(mirrored);
                        }
                        urls.push(url.clone());
                        if let Some(mirror_urls) = source
                            .get("mirror_urls")
                            .and_then(serde_json::Value::as_array)
                        {
                            urls.extend(
                                mirror_urls
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(str::to_owned),
                            );
                        }
                        let overlay = string_map("overlay");
                        let mut attributes = vec![
                            ("urls", V::Strings(urls)),
                            ("integrity", V::String(integrity)),
                            (
                                "strip_prefix",
                                V::String(text("strip_prefix").unwrap_or_default()),
                            ),
                            ("remote_patches", V::StringDict(patches)),
                            (
                                "remote_file_urls",
                                V::StringListDict(
                                    overlay
                                        .iter()
                                        .map(|(file, _)| {
                                            (
                                                file.clone(),
                                                vec![construct(&[
                                                    "modules", name, version, "overlay", file,
                                                ])],
                                            )
                                        })
                                        .collect(),
                                ),
                            ),
                            ("remote_file_integrity", V::StringDict(overlay)),
                            ("remote_module_file_urls", V::Strings(vec![module_file_url])),
                            (
                                "remote_module_file_integrity",
                                V::String(module_file_integrity),
                            ),
                            ("remote_patch_strip", V::Int(patch_strip)),
                        ];
                        if let Some(archive_type) =
                            text("archive_type").filter(|value| !value.is_empty())
                        {
                            attributes.push(("type", V::String(archive_type)));
                        }
                        found(HTTP, "http_archive", attributes)
                    }
                    other => Err(format!(
                        "Invalid source type \"{other}\" for module {name}@{version}"
                    )),
                }
            }
            (ModuleSource::LocalPath(path), _) => found(
                LOCAL,
                "local_repository",
                vec![("path", V::String(path.display().to_string()))],
            ),
            (ModuleSource::Git { spec, .. }, _) => found(
                GIT,
                "git_repository",
                vec![
                    ("remote", V::String(spec.remote.clone())),
                    ("commit", V::String(spec.commit.clone())),
                ],
            ),
            (ModuleSource::Archive { spec, .. }, _) => {
                let mut attributes = vec![("urls", V::Strings(spec.urls.clone()))];
                for (name, value) in [
                    ("integrity", &spec.integrity),
                    ("strip_prefix", &spec.strip_prefix),
                    ("type", &spec.archive_type),
                    ("build_file_content", &spec.build_file_content),
                ] {
                    if !value.is_empty() {
                        attributes.push((name, V::String(value.clone())));
                    }
                }
                found(HTTP, "http_archive", attributes)
            }
        }
    }

    /// `mod tidy` (BazelModTidyFunction): the `use_repo` fixups of the
    /// root module's ordinary extensions — the extension's identity as the
    /// root spells it (`extensionBzlFile%name`) and buildozer commands of the
    /// root MODULE.bazel — and the failures of the extensions that failed
    /// (each evaluated without the import check, like its eval-only key).
    /// `proxy_name` names a `use_extension` proxy by its location.
    pub fn root_extension_fixups(
        &self,
        proxy_name: &dyn Fn(&str) -> String,
    ) -> Result<RootFixups, String> {
        // BazelModTidyFunction fixes each proxy in the module file segment
        // that contains it and formats every segment; the native fixups
        // name MODULE.bazel only.
        if let Some(module) = self.root_module()?.module_file()
            && !module.included_files.is_empty()
        {
            return Err(
                "mod tidy of a root module with include() segments is not implemented by the native profile (the use_repo fixups and formatting of the included files)"
                    .to_owned(),
            );
        }
        self.state.eval_only.store(true, Ordering::Relaxed);
        let runtime = self.direct_runtime()?;
        let mut fixups = Vec::new();
        let mut errors = Vec::new();
        for (id, group) in &runtime.catalog.ordinary_groups {
            let Some(root) = &group.root_usage else {
                continue;
            };
            match self.evaluate_ordinary_group(id) {
                Err(error) => errors.push(error),
                Ok(prepared) => {
                    let Some(metadata) = &prepared.metadata else {
                        continue;
                    };
                    let all: Vec<String> = prepared.repositories.keys().cloned().collect();
                    match crate::extension_metadata::fixup_commands(
                        metadata, root, &all, proxy_name,
                    ) {
                        Ok(Some(commands)) => {
                            let file = root
                                .proxies
                                .first()
                                .map_or(String::new(), |proxy| proxy.extension_bzl_file.clone());
                            fixups.push((format!("{file}%{}", root.extension_name), commands));
                        }
                        Ok(None) => {}
                        Err(error) => errors.push(error),
                    }
                }
            }
        }
        Ok((fixups, errors))
    }

    /// The keyword argument order of the `use_repo_rule` declaration `name`
    /// of `owner`'s innate extension `raw_identity`.
    fn direct_attribute_order(&self, owner: &str, raw_identity: &str, name: &str) -> Vec<String> {
        let Ok(graph) = self.resolve_graph() else {
            return Vec::new();
        };
        let module = if owner.is_empty() {
            &graph.root
        } else {
            match graph.modules.get(owner) {
                Some(module) => &module.module,
                None => return Vec::new(),
            }
        };
        module
            .extension_usages
            .iter()
            .filter(|usage| {
                usage.identity.is_repo_rule() && usage.identity.extension_name == raw_identity
            })
            .flat_map(|usage| &usage.tags)
            .find(|tag| {
                tag.attributes
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    == Some(name)
            })
            .map(|tag| tag.attribute_order.clone())
            .unwrap_or_default()
    }

    /// How many module extensions this invocation resolved — evaluated or
    /// reused from an up-to-date MODULE.bazel.lock entry (prepared ordinary
    /// groups with a ready result either way). BazelLockFileModule.
    /// afterCommand collects the SingleExtensionValues "evaluated in the
    /// current build" (:105-111) — demand-driven, like
    /// SingleExtensionEvalFunction. Count-only input for the write-path
    /// diagnostic: the catalog is metadata-only, and a resolution error
    /// maps to 0, which merely omits the diagnostic.
    pub fn resolved_module_extensions(&self) -> usize {
        self.direct_runtime()
            .map(|runtime| {
                runtime
                    .ordinary
                    .values()
                    .filter(|slot| slot.ready().is_some())
                    .count()
            })
            .unwrap_or(0)
    }

    /// The main repository mapping's apparent names in Bazel's entry order
    /// (BazelDepGraphValue.getRepositoryMapping, bzlmod/BazelDepGraphValue.java:126-160,
    /// with RepositoryMapping.withAdditionalMappings putting extension imports
    /// first, :108-117; Module.getRepoMappingWithBazelDepsOnly, Module.java:49-68:
    /// `""`, the root's repo name, then bazel_deps in declaration order).
    /// RepositoryMapping.getInverse returns the FIRST of these for a canonical
    /// name (cmdline/RepositoryMapping.java:142-150). The native mapping
    /// itself is name-ordered; names missing here fall back to it.
    pub fn main_mapping_order(&self) -> Vec<String> {
        self.mapping_order("")
    }

    /// [`Self::main_mapping_order`] of the module repository `canonical`
    /// (only the root module sees itself as `""`).
    pub fn mapping_order(&self, canonical: &str) -> Vec<String> {
        let Ok(graph) = self.resolve_graph() else {
            return Vec::new();
        };
        let root = if canonical.is_empty() {
            &graph.root
        } else {
            match graph.modules.get(canonical) {
                Some(module) => &module.module,
                None => return Vec::new(),
            }
        };
        let mut names = Vec::new();
        // ModuleExtensionUsages of one extension merge in first-use order.
        let mut usages: Vec<&crate::bzlmod::ExtensionUsage> = Vec::new();
        for usage in &root.extension_usages {
            if !usages.iter().any(|known| known.identity == usage.identity) {
                usages.push(usage);
            }
        }
        for first in usages {
            for usage in root
                .extension_usages
                .iter()
                .filter(|usage| usage.identity == first.identity)
            {
                names.extend(usage.imports.iter().map(|import| import.local_name.clone()));
            }
        }
        if canonical.is_empty() {
            names.push(String::new());
        }
        if let Some(module) = &root.module {
            names.push(module.effective_repo_name().to_owned());
        }
        names.extend(
            root.effective_dependencies()
                .filter_map(|dependency| dependency.effective_repo_name())
                .map(str::to_owned),
        );
        names
    }

    /// Canonical repository roots already materialized by this repository set
    /// (the current invocation): main, local_path modules of a resolved graph,
    /// published registry/Git/built-in trees and generated repositories whose
    /// demand completed. Never resolves, fetches or executes anything; stale
    /// trees and private stages are never listed. Includes the roots a
    /// loading worker's warm-reuse probe published (published store trees,
    /// which anchor links in any order anyway; [`Self::link_policy`]).
    pub fn materialized_roots(&self) -> Vec<(String, PathBuf)> {
        self.roots_materialized(false)
    }

    /// [`Self::materialized_roots`] as the sequential engine sees them (W6
    /// review F2 and its follow-ups). The invariant: at every point of the
    /// coordinator, a direct or extension-generated repository's root
    /// counts exactly when the sequential engine (one loading thread) has
    /// obtained it by that point, which is when
    /// - the coordinator demanded it (outside no-demand mode; a filled slot
    ///   included), or
    /// - the coordinator committed a load unit, or ran a load inline, that
    ///   obtained it: the package's root, and the root of every `.bzl`
    ///   module the load reached — recorded on a worker by [`UnitRoots`]
    ///   and noted at the commit, noted at once on the coordinator; or
    /// - the coordinator, or a load it committed or ran inline, hit a
    ///   worker-fillable, invocation-wide memo whose miss path demands it:
    ///   the root that such a memo demands on its miss path counts at a hit
    ///   ([`Self::note_obtained`]: at once on the coordinator, in a
    ///   worker's unit from its commit), whoever filled the memo — the
    ///   sequential engine's lookup there demands it, or an earlier one, a
    ///   miss, did. There are two such memos: the shared `.bzl` cache (a
    ///   module's root, `Loader::source_path`; a worker may have evaluated
    ///   the module for a unit the build never commits, or one that
    ///   aborted) and the ignored subdirectories
    ///   ([`Self::ignored_subdirectories`]: the repository's root;
    ///   target-pattern expansion asks for them before the root, which a
    ///   filtered-out pattern never demands); or
    /// - transitively, the warm-reuse probe that published a root that
    ///   counts obtained it while checking that root's recorded inputs
    ///   ([`DemandSlot::obtained`]): the coordinator's evaluation of the
    ///   root runs the same check and demands the same roots.
    ///
    /// No other memo a worker can fill demands a root on its miss path
    /// only (the audit in docs/PARALLEL_ANALYSIS.md); the definition `.bzl`
    /// cache's hits skip a module's root too, but only coordinator-only
    /// definition loads fill it. Registry, Git and built-in roots are only
    /// ever materialized outside no-demand mode. So a key formed from these
    /// roots ([`Self::friendly_repository`]) is the sequential engine's
    /// whatever phase-1 prefetch or pattern-loading workers published,
    /// provided the files a probe checks do not change during the
    /// invocation.
    fn sequential_roots(&self) -> Vec<(String, PathBuf)> {
        self.roots_materialized(true)
    }

    /// The roots of [`Self::materialized_roots`] (`sequential` false) or of
    /// [`Self::sequential_roots`].
    fn roots_materialized(&self, sequential: bool) -> Vec<(String, PathBuf)> {
        let mut roots = Vec::new();
        self.visit_roots_materialized(sequential, |name, root| {
            roots.push((name.to_owned(), root.to_path_buf()));
        });
        roots
    }

    /// How many roots [`Self::roots_materialized`] lists now, without
    /// building the list. Roots only ever begin to count (a slot fills
    /// once, a group is prepared once, a root counting for the sequential
    /// engine keeps counting) and never change their path, so two lists
    /// of one set of the same length are the same list
    /// ([`Self::link_policy`]'s cache).
    pub(crate) fn roots_materialized_count(&self, sequential: bool) -> usize {
        let mut count = 0;
        self.visit_roots_materialized(sequential, |_, _| count += 1);
        count
    }

    /// [`Self::roots_materialized`]'s roots, in its order.
    fn visit_roots_materialized(&self, sequential: bool, mut visit: impl FnMut(&str, &Path)) {
        let ready = |slot: &DemandSlot<PathBuf>| {
            if sequential {
                slot.sequential().is_some()
            } else {
                slot.ready().is_some()
            }
        };
        visit("", &self.state.root);
        if let Some(pinned) = self.pinned_tables() {
            // Pinned: every recorded root (published trees anchor links in
            // any order anyway, crate::source_links::StoreTrees).
            for (name, root) in &pinned.roots {
                visit(name, &root.path);
            }
            return;
        }
        if let Some(Ok(graph)) = self.state.resolved.get() {
            for (name, module) in &graph.modules {
                if let ModuleSource::LocalPath(root) = &module.source {
                    visit(name, root);
                }
            }
        }
        if let Some(registry_roots) = self.state.registry_roots.get() {
            for (name, slot) in registry_roots {
                if let Some(Ok(root)) = slot.get() {
                    visit(name, root);
                }
            }
        }
        if let Some(Ok(runtime)) = self.state.direct.get() {
            for (name, slot) in &runtime.roots {
                if ready(slot)
                    && let Some(root) = slot.ready()
                {
                    visit(name, root);
                }
            }
            // Groups are prepared outside no-demand mode only.
            for slot in runtime.ordinary.values() {
                if let Some(prepared) = slot.ready() {
                    for repository in prepared.repositories.values() {
                        if ready(&repository.root)
                            && let Some(root) = repository.root.ready()
                        {
                            visit(&repository.canonical_name, root);
                        }
                    }
                }
            }
        }
    }

    /// The coordinator committed a load unit that obtained these roots on
    /// a worker ([`UnitRoots`]): the sequential engine demands them at that
    /// load, so from now on they count for [`Self::sequential_roots`], with
    /// the roots their publishing probes obtained.
    pub(crate) fn note_committed_roots(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        // The extension groups an evaluator's pool load used speculatively
        // ([`EvalAdoption`]): prepared here first, where the sequential
        // engine's load prepares them, before their repositories count.
        for id in names
            .iter()
            .filter_map(|name| name.strip_prefix(EVAL_GROUP_KEY))
        {
            self.commit_eval_group(id);
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return;
        };
        for name in names {
            if let Some(slot) = runtime.root_slot(name) {
                self.count_root(runtime, slot);
            }
        }
    }

    /// `slot`, the root of `canonical`, was just obtained on this thread:
    /// on a loading worker (no-demand mode) its unit records it for the
    /// commit ([`UnitRoots`]); on the coordinator it counts at once, with
    /// what its publishing probe obtained ([`Self::count_root`]).
    fn note_root_obtained(
        &self,
        runtime: &DirectRuntime,
        canonical: &str,
        slot: &DemandSlot<PathBuf>,
    ) {
        if crate::repository_demand::no_demand_active() {
            UnitRoots::note(canonical, slot);
        } else {
            self.count_root(runtime, slot);
        }
    }

    /// The sequential engine obtains `slot`'s root now (on the
    /// coordinator): it counts ([`DirectRuntime::mark_sequential`]), after
    /// the extension groups the speculation that published it — or one
    /// whose publication it, transitively, obtained — used speculatively
    /// other than their own (cold-p7: `EVAL_GROUP_KEY` keys among the
    /// obtained ones) are committed here, where the rule's sequential
    /// execution demands them: the speculation's commit, with its lockfile
    /// checks, or the coordinator's own preparation, which must be the very
    /// preparation the root was computed with — otherwise the command fails
    /// closed naming the input that changed ([`Self::check_eval_group`]),
    /// as for a pool load that used a group's speculative preparation.
    fn count_root(&self, runtime: &DirectRuntime, slot: &DemandSlot<PathBuf>) {
        // Every time, not only when it begins to count: a demand of a
        // filled slot marks it before its caller gets here
        // (`DemandSlot::note_demanded`); the commits are idempotent. The
        // keys are direct: a probe or speculation that obtained a root
        // published so noted its groups among its own (`UnitRoots::note`).
        if slot.ready().is_some() {
            for id in slot
                .obtained()
                .iter()
                .filter_map(|key| key.strip_prefix(EVAL_GROUP_KEY))
            {
                // Committed as that very preparation already: nothing to do.
                let committed = runtime
                    .ordinary
                    .get(id)
                    .and_then(DemandSlot::ready)
                    .zip(self.speculated_group(id))
                    .is_some_and(|(prepared, used)| Arc::ptr_eq(prepared, used));
                if !committed {
                    self.commit_eval_group(id);
                }
            }
        }
        runtime.mark_sequential(slot);
    }

    /// A worker-fillable, invocation-wide memo served a value whose miss
    /// path demands `repository`'s root (W6 review F2 follow-ups): a
    /// module of `repository` from the shared `.bzl` cache — the
    /// sequential engine's load of it reads it from that root
    /// (`Loader::source_path`), the first load evaluates it there — or
    /// `repository`'s ignored subdirectories
    /// ([`Self::ignored_subdirectories`]). Whoever filled the memo may have
    /// been a worker, possibly for a unit the build never commits or one
    /// that aborted. Noted like a demand of the root that finds it filled:
    /// on a loading worker in its unit, on the coordinator at once (an
    /// inline re-run's load runs the module extensions it demands before
    /// its commit). Never evaluates anything; only a filled direct or
    /// extension-generated root slot is noted. The main repository and
    /// local_path modules always count, and only the coordinator
    /// materializes registry, Git and built-in trees: they need no noting.
    pub(crate) fn note_obtained(&self, repository: &str) {
        if repository.is_empty() {
            return;
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return;
        };
        let slot = runtime.root_slot(repository).or_else(|| {
            // A repository of a group the evaluator's pool load uses
            // speculatively (its commit prepares the group first).
            let (prefix, generated) = repository.rsplit_once('+')?;
            let id = runtime.catalog.ordinary_routes.get(prefix)?;
            // (An extension's speculative preparation uses it as it uses
            // the group for a load: `adopt_speculated_group`, its commit
            // checking that very preparation — cold-p7.)
            if let Some(prepared) = self.adopt_speculated_group(id) {
                return prepared
                    .repositories
                    .get(generated)
                    .map(|repository| &repository.root);
            }
            self.note_unprepared_group(id, repository);
            None
        });
        let Some(slot) = slot else {
            return;
        };
        // A root that counts already counts with what its probe obtained.
        if slot.ready().is_none() || slot.sequential().is_some() {
            return;
        }
        self.note_root_obtained(runtime, repository, slot);
    }

    /// A memo hit served a module of `repository`, a repository of the
    /// group `id`, which the coordinator has not prepared: only an
    /// evaluator's pool load can have filled such an entry, on the group's
    /// speculative preparation ([`EvalAdoption`]). The sequential engine's
    /// lookup there demands the root, preparing the group: on a thread
    /// that may demand, that happens here; on a no-demand thread (a load
    /// that does not adopt), the group and the root are noted for the
    /// unit's commit, which prepares the group first
    /// ([`Self::note_committed_roots`]), and a sentinel is counted (an
    /// evaluator's attempt other than a package load leaves itself to the
    /// sequential pass).
    fn note_unprepared_group(&self, id: &str, repository: &str) {
        if !lock_ignoring_poison(&self.state.eval_used_groups).contains(id) {
            return;
        }
        if !crate::repository_demand::no_demand_active() {
            let _ = self.root(repository);
            return;
        }
        crate::repository_demand::note_sentinel_about(|| format!("unprepared group {id}"));
        UNIT_ROOTS.with(|roots| {
            if let Some(roots) = roots.borrow_mut().as_mut() {
                roots.insert(format!("{EVAL_GROUP_KEY}{id}"));
                roots.insert(repository.to_owned());
            }
        });
    }

    /// Start parallel fetching for this set (crate::repository_speculation,
    /// with the phase-1 prefetcher): at most `width` repository rules
    /// execute ahead of their sequential demand; `listener` runs after each
    /// root a speculation published. Off for a pinned set, while a replay
    /// capture records local rules only the coordinator executes anyway,
    /// and with `BAZEL_RS_DEBUG_NO_SPECULATION`.
    pub(crate) fn start_speculation(
        &self,
        width: usize,
        listener: crate::repository_speculation::Listener,
        jitter_millis: u64,
    ) {
        if width <= 1
            || self.state.publication_proof
            || self.state.pinned.is_some()
            || std::env::var_os("BAZEL_RS_DEBUG_NO_SPECULATION").is_some()
        {
            return;
        }
        let this = self.clone();
        self.state.speculation.start(
            width,
            Arc::new(move |canonical: &str| this.speculation_job(canonical)),
            listener,
            jitter_millis,
        );
    }

    /// Warm the registry module roots ahead of their demand with at most
    /// `width` workers (crate::module_root_warm; `width` <= 1: off). Never
    /// for a pinned set.
    pub(crate) fn enable_root_warming(&self, width: usize) {
        let width = if self.state.pinned.is_some() || self.state.publication_proof {
            0
        } else {
            width
        };
        self.state.root_warmer.enable(width);
    }

    /// Own root-warming workers for one invocation, independently of the
    /// CLI's intentionally leaked Engine/RepositorySet analysis graph.
    pub fn root_warming_scope(&self) -> RootWarmingScope {
        self.state.root_warmer.scope()
    }

    /// Execute the direct or generated (of a prepared group) repositories
    /// `names` ahead of their demand on the speculation pool, when one
    /// runs; ones already materialized or of an unprepared group are left
    /// to their demand. Scheduling only.
    pub(crate) fn fetch_ahead<'a>(&self, names: impl Iterator<Item = &'a str>) {
        if self.state.publication_proof || !self.state.speculation.accepting() {
            return;
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return;
        };
        for name in names {
            if let Some(slot) = runtime.root_slot(name)
                && slot.ready().is_none()
            {
                self.state.speculation.request(name);
            }
        }
    }

    /// The files `labels` name are about to be loaded (the `load()`
    /// statements of a file the sequential engine entered): warm their
    /// module roots and, transitively, those of their loads
    /// (crate::module_root_warm). Never demands or records anything.
    pub(crate) fn warm_loads(&self, labels: &[Label]) {
        if labels.is_empty() || self.state.publication_proof {
            return;
        }
        // Direct and extension-generated repositories (of a prepared
        // group) execute on the speculation pool when one runs.
        if let Some(Ok(runtime)) = self.state.direct.get() {
            let mut requested = BTreeSet::new();
            for label in labels {
                if label.repository.is_empty() || !requested.insert(label.repository.as_str()) {
                    continue;
                }
                match runtime.root_slot(&label.repository) {
                    Some(slot) if slot.ready().is_none() => {
                        self.state.speculation.request(&label.repository);
                    }
                    Some(_) => {}
                    None => {
                        // A repository of a group not prepared yet: the
                        // batch's first load prepares it.
                        let group = label
                            .repository
                            .rsplit_once('+')
                            .and_then(|(prefix, _)| runtime.catalog.ordinary_routes.get(prefix))
                            .filter(|id| {
                                runtime
                                    .ordinary
                                    .get(*id)
                                    .is_some_and(|slot| slot.ready().is_none())
                            });
                        if let Some(id) = group
                            && self.state.speculation.accepting()
                        {
                            lock_ignoring_poison(&self.state.pending_speculation)
                                .entry(id.clone())
                                .or_default()
                                .push(label.repository.to_string());
                        }
                    }
                }
            }
        }
        if self.state.root_warmer.enabled() {
            self.state.root_warmer.request(self, labels.iter().cloned());
        }
    }

    /// The registered toolchain (or execution platform) patterns are
    /// about to be expanded together (RegisteredToolchainsFunction):
    /// warm the module roots their packages and the module extensions
    /// generating their repositories load from.
    pub(crate) fn warm_registrations(&self, patterns: &[(String, String)]) {
        if !self.state.root_warmer.enabled() {
            return;
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return;
        };
        let files = crate::observed_fs::discard(|| {
            let _guard = crate::repository_demand::no_demand();
            let mut files = Vec::new();
            for (repository, pattern) in patterns {
                let text = pattern.trim_start_matches('-');
                let base = text
                    .rsplit_once(':')
                    .map_or(text, |(base, _)| base)
                    .trim_end_matches("/...")
                    .trim_end_matches("...");
                let Ok(label) = self.parse(&format!("{base}:BUILD"), repository, "") else {
                    continue;
                };
                if let Some((prefix, _)) = label.repository.rsplit_once('+')
                    && let Some(group) = runtime
                        .catalog
                        .ordinary_routes
                        .get(prefix)
                        .and_then(|id| runtime.catalog.ordinary_groups.get(id))
                {
                    files.push(group.label.clone());
                    continue;
                }
                for name in ["BUILD.bazel", "BUILD"] {
                    files.push(Label {
                        name: name.into(),
                        ..label.clone()
                    });
                }
            }
            files
        });
        self.state.root_warmer.request(self, files);
    }

    /// The repositories of registration `patterns` (every one the
    /// expansion demands: a `/...` pattern's root, a package's), prepared
    /// ahead for the evaluator's pool (cold-eval P4a/P4b): an extension
    /// group not prepared yet is requested for its speculative preparation
    /// (evaluated ahead when no lockfile entry is reusable), and its
    /// repository executed ahead with that preparation once it finished; a
    /// repository of a prepared group, or a direct one, is requested from
    /// repository speculation. Scheduling only: what they publish counts
    /// where the sequential engine obtains it, as any speculation's.
    pub(crate) fn prepare_registrations_ahead(&self, patterns: &[(String, String)]) {
        if !self.state.speculation.accepting() {
            return;
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return;
        };
        // Once per pattern list (every attempt of the registrations' node
        // asks again).
        let key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            patterns.hash(&mut hasher);
            hasher.finish()
        };
        if !lock_ignoring_poison(&self.state.ahead_registrations).insert(key) {
            return;
        }
        let repositories: BTreeSet<String> = crate::observed_fs::discard(|| {
            let _guard = crate::repository_demand::no_demand();
            patterns
                .iter()
                .filter_map(|(repository, pattern)| {
                    let text = pattern.trim_start_matches('-');
                    let base = text.rsplit_once(':').map_or(text, |(base, _)| base);
                    // `@r//...` names `@r//`, `@r//p/...` names `@r//p`.
                    let base = match base.strip_suffix("...") {
                        Some(directory) if directory.ends_with("//") => directory,
                        Some(directory) => directory.strip_suffix('/').unwrap_or(directory),
                        None => base,
                    };
                    self.parse(&format!("{base}:BUILD"), repository, "")
                        .ok()
                        .map(|label| label.repository.to_string())
                })
                .collect()
        });
        ahead_debug(|| format!("registrations ahead: {} repositories", repositories.len()));
        for canonical in repositories {
            if let Some(entry) = runtime.catalog.repositories.get(&canonical) {
                if runtime
                    .groups
                    .get(&entry.group_id)
                    .and_then(DemandSlot::ready)
                    .is_some_and(|prepared| !prepared.definition.local)
                {
                    self.state.speculation.request(&canonical);
                }
                continue;
            }
            let Some((prefix, name)) = canonical.rsplit_once('+') else {
                continue;
            };
            let Some(id) = runtime.catalog.ordinary_routes.get(prefix) else {
                continue;
            };
            match runtime.ordinary.get(id).and_then(DemandSlot::ready) {
                Some(prepared) => {
                    if prepared
                        .repositories
                        .get(name)
                        .is_some_and(|repository| !repository.definition.local)
                    {
                        self.state.speculation.request(&canonical);
                    }
                }
                None => {
                    lock_ignoring_poison(&self.state.ahead_after_group)
                        .entry(id.clone())
                        .or_default()
                        .insert(canonical.clone());
                    self.request_eval_group(id);
                    // Finished already: requested now.
                    if self.speculated_group(id).is_some() {
                        self.request_after_group(id);
                    }
                }
            }
        }
    }

    /// The repositories [`Self::prepare_registrations_ahead`] noted for the
    /// group `id`, whose speculative preparation finished: executed ahead
    /// with that preparation, as for a pool load waiting for one
    /// ([`Self::eval_local_blocker`]).
    fn request_after_group(&self, id: &str) {
        let pending = lock_ignoring_poison(&self.state.ahead_after_group).remove(id);
        for canonical in pending.unwrap_or_default() {
            let sentinel = format!(
                "{}: runtime {}:repository:{canonical} is unfetched",
                crate::repository_demand::NEEDS_REPOSITORY,
                self.state.runtime_id
            );
            if let Some(canonical) = self.eval_local_blocker(&sentinel) {
                self.request_eval_local(canonical);
            }
        }
    }

    /// The packages registration `patterns` name directly (a label's or a
    /// `:all` pattern's; not `/...`), parsed as [`Self::warm_registrations`]
    /// parses them (nothing observed, nothing demanded; an unparsable
    /// pattern names none): the evaluator loads them ahead on its pool.
    pub(crate) fn registration_packages(
        &self,
        patterns: &[(String, String)],
    ) -> Vec<crate::label::PackageId> {
        crate::observed_fs::discard(|| {
            let _guard = crate::repository_demand::no_demand();
            let mut packages: Vec<crate::label::PackageId> = Vec::new();
            for (repository, pattern) in patterns {
                if pattern.starts_with('-') || pattern.ends_with("...") || pattern.contains("/...:")
                {
                    continue;
                }
                let base = pattern
                    .rsplit_once(':')
                    .map_or(pattern.as_str(), |(base, _)| base);
                let Ok(label) = self.parse(&format!("{base}:BUILD"), repository, "") else {
                    continue;
                };
                let package = label.package_id();
                if !packages.contains(&package) {
                    packages.push(package);
                }
            }
            packages
        })
    }

    /// Whether [`Self::warm_root`] can know `repository`'s root: the main
    /// repository, a local_path module, or a registry module (not the
    /// built-in `@bazel_tools`).
    pub(crate) fn warmable_root(&self, repository: &str) -> bool {
        if repository.is_empty() {
            return true;
        }
        let Some(Ok(graph)) = self.state.resolved.get() else {
            return false;
        };
        repository != "bazel_tools"
            && graph.modules.get(repository).is_some_and(|module| {
                matches!(
                    module.source,
                    ModuleSource::LocalPath(_) | ModuleSource::Registry { .. }
                )
            })
    }

    /// `repository`'s root for a warm-up worker: the main repository's or
    /// a local_path module's, a materialized registry module's, or a
    /// registry module's tree published into the store now (never filling
    /// its demand slot, never recording; crate::module_root_warm).
    pub(crate) fn warm_root(&self, repository: &str) -> Option<PathBuf> {
        self.warm_root_with(repository, false)
    }

    /// [`Self::warm_root`]; `offline`: never over the network
    /// (`warm_registry_source_root`).
    fn warm_root_with(&self, repository: &str, offline: bool) -> Option<PathBuf> {
        if repository.is_empty() {
            return Some(self.state.root.clone());
        }
        let graph = self.state.resolved.get()?.as_ref().ok()?;
        let module = graph.modules.get(repository)?;
        if let Some(Some(Ok(root))) = self
            .state
            .registry_roots
            .get()
            .and_then(|roots| roots.get(repository))
            .map(OnceLock::get)
        {
            return Some(root.clone());
        }
        match &module.source {
            ModuleSource::LocalPath(root) => Some(root.clone()),
            ModuleSource::Registry {
                registry,
                name,
                version,
                module_file,
                local_patches,
                ..
            } if repository != "bazel_tools" => {
                let cache = self.state.absolute_source_cache.get()?.as_ref().ok()?;
                crate::observed_fs::discard(|| {
                    warm_registry_source_root(
                        &self.state.options.registry_session,
                        registry,
                        name,
                        version,
                        module_file,
                        cache,
                        local_patches,
                        self.repository_downloads_enabled(),
                        offline,
                    )
                })
            }
            _ => None,
        }
    }

    /// The labels the file `package`/`name` of `repository` (at `root`)
    /// loads, resolved with the repository's base mapping
    /// (crate::module_root_warm).
    pub(crate) fn crawl_loads(
        &self,
        repository: &str,
        root: &Path,
        package: &str,
        name: &str,
    ) -> Vec<Label> {
        let Some(Ok(graph)) = self.state.resolved.get() else {
            return Vec::new();
        };
        let mapping = if repository.is_empty() {
            &graph.root_mapping
        } else {
            match graph.modules.get(repository) {
                Some(module) => &module.mapping,
                None => return Vec::new(),
            }
        };
        let path = root.join(package).join(name);
        crate::module_root_warm::file_loads(&path, repository, package, mapping)
    }

    /// Stop parallel fetching: speculations in flight are cancelled (and
    /// awaited), queued ones dropped; finished outcomes stay for the
    /// coordinator's demand.
    pub(crate) fn stop_speculation(&self) {
        self.state.speculation.stop();
    }

    /// Prepare the extension groups the root module uses ahead of their
    /// sequential demand on at most `width` workers
    /// (crate::extension_speculation), until the returned guard drops. Off
    /// with one loading thread, for a pinned set, a publication proof,
    /// `mod tidy`, the cquery current-loading experiment, without the
    /// definition `.bzl` cache, and with
    /// `BAZEL_RS_DEBUG_NO_SPECULATION` or
    /// `BAZEL_RS_DEBUG_NO_EXTENSION_SPECULATION`.
    pub fn start_extension_speculation(&self, width: usize) -> ExtensionSpeculationGuard {
        let guard = ExtensionSpeculationGuard(self.clone());
        if width <= 1
            || self.state.pinned.is_some()
            || self.state.publication_proof
            || self.state.eval_only.load(Ordering::Relaxed)
            || self.state.current_loading.load(Ordering::Relaxed)
            || std::env::var_os("BAZEL_RS_DEBUG_NO_SPECULATION").is_some()
            || std::env::var_os("BAZEL_RS_DEBUG_NO_EXTENSION_SPECULATION").is_some()
            || std::env::var_os("BAZEL_RS_LOADING_NO_DEMAND").is_some()
            // The uncached definition loader prints straight to stderr.
            || !self.definition_cache_allowed()
            || self.state.options.registry_session.session().is_none()
        {
            return guard;
        }
        // Started once the module graph is resolved and the extension
        // catalog built (now, or at its lazy construction: `direct_runtime`).
        self.state
            .extension_speculation_armed
            .store(width, Ordering::SeqCst);
        if self.state.resolved.get().is_some_and(Result::is_ok) {
            let _ = self.direct_runtime();
        }
        guard
    }

    /// [`Self::start_extension_speculation`] once the module graph is
    /// resolved: request the groups the root module uses.
    fn launch_extension_speculation(&self) {
        let width = self
            .state
            .extension_speculation_armed
            .swap(0, Ordering::SeqCst);
        if width <= 1 {
            return;
        }
        let Ok(runtime) = self.direct_runtime() else {
            return;
        };
        // Warm module roots live in the store (`speculative_registry_root`).
        if self.source_cache_path().is_err() {
            return;
        }
        self.state.speculative_groups.get_or_init(|| {
            runtime
                .catalog
                .ordinary_groups
                .keys()
                .map(|id| (id.clone(), OnceLock::new()))
                .collect()
        });
        let ids: Vec<&String> = runtime
            .catalog
            .ordinary_groups
            .iter()
            .filter(|(id, group)| {
                group
                    .participants
                    .iter()
                    .any(|participant| participant.is_root)
                    && runtime
                        .ordinary
                        .get(*id)
                        .is_some_and(|slot| slot.ready().is_none())
            })
            .map(|(id, _)| id)
            .collect();
        // Without root usages the pool still serves the evaluator's
        // evaluations ahead (cold-eval P4b).
        if ids.is_empty() && !self.evaluated_ahead_possible() {
            return;
        }
        let this = self.clone();
        self.state.extension_speculation.start(
            // (Workers start only for queued work: evaluations ahead request
            // groups beyond the root module's, cold-eval P4b.)
            width,
            Arc::new(move |id: &str| this.extension_speculation_job(id)),
            crate::engine::loading_jitter_millis(),
        );
        for id in ids {
            self.state.extension_speculation.request(id);
        }
        // Hidden test hook: the speculations finish before the command
        // goes on (whatever it does next sees them finished).
        if std::env::var_os("BAZEL_RS_DEBUG_EXTENSION_SPECULATION_WAIT").is_some() {
            self.state.extension_speculation.wait_idle();
        }
    }

    /// Queue again the extension speculations blocked on a demand that is
    /// satisfied now ([`Self::sentinel_ready`]).
    fn retry_extension_speculations(&self) {
        if !self.state.extension_speculation.any_blocked() {
            return;
        }
        self.state
            .extension_speculation
            .retry(&|blocked| self.extension_sentinel_ready(blocked));
    }

    /// [`Self::sentinel_ready`] for an extension speculation: a group
    /// another speculation prepared counts as ready
    /// ([`Self::adopt_speculated_group`]).
    fn extension_sentinel_ready(&self, blocked: &str) -> bool {
        self.sentinel_ready(blocked)
            || self
                .speculated_group_blocker(blocked)
                .is_some_and(|id| self.speculated_group(id).is_some())
            || self.speculated_root_ready(blocked)
    }

    /// Whether the sentinel `blocked` names a repository of a group that
    /// is only prepared speculatively, whose root a repository speculation
    /// published into that preparation (cold-eval P4b: a speculation using
    /// the preparation is served by it).
    fn speculated_root_ready(&self, blocked: &str) -> bool {
        let Some(canonical) = sentinel_repository(blocked) else {
            return false;
        };
        let Some((prefix, name)) = canonical.rsplit_once('+') else {
            return false;
        };
        let Ok(runtime) = self.direct_runtime() else {
            return false;
        };
        runtime
            .catalog
            .ordinary_routes
            .get(prefix)
            .and_then(|id| self.speculated_group(id))
            .and_then(|prepared| prepared.repositories.get(name))
            .is_some_and(|repository| repository.root.ready().is_some())
    }

    /// The coordinator obtained a direct or generated repository's root:
    /// extension speculations blocked on it may go on.
    fn retry_root_blocked(&self) {
        if !crate::repository_demand::no_demand_active() {
            self.retry_extension_speculations();
        }
    }

    /// The group whose preparation the no-demand sentinel `blocked` names.
    fn speculated_group_blocker<'a>(&self, blocked: &'a str) -> Option<&'a str> {
        let start = blocked.find(crate::repository_demand::NEEDS_REPOSITORY)?;
        let rest = blocked[start + crate::repository_demand::NEEDS_REPOSITORY.len()..]
            .strip_prefix(": runtime ")?;
        let (_, key) = rest.split_once(':')?;
        let (key, _) = key.split_once(" is unfetched")?;
        key.strip_prefix("prepare:ordinary:")
    }

    /// The finished speculative preparation of the group `id`, if any.
    fn speculated_group(&self, id: &str) -> Option<&Arc<PreparedOrdinary>> {
        self.state.speculative_groups.get()?.get(id)?.get()
    }

    /// On a speculative extension preparation's thread: the speculative
    /// preparation of the group `id`, which the coordinator has not
    /// prepared yet, to use instead (noted for the commit, which prepares
    /// `id` on the coordinator first and keeps the outcome only when that
    /// is this very preparation). `None` elsewhere.
    fn adopt_speculated_group(&self, id: &str) -> Option<&PreparedOrdinary> {
        if !crate::extension_speculation::active() {
            return self.eval_adopt_group(id).map(|prepared| &**prepared);
        }
        let prepared = self.speculated_group(id)?;
        ADOPTED.with(|adopted| {
            let mut adopted = adopted.borrow_mut();
            if !adopted.0.iter().any(|(adopted, _)| adopted == id) {
                // Its writes so far precede this group's preparation in
                // the sequential order, but its commit writes them after
                // every used group's: at any group, not just the first, a
                // write held already makes the outcome unusable.
                adopted.1 |= crate::ui::deferred_pending();
                adopted.0.push((id.to_owned(), prepared.clone()));
            }
        });
        Some(prepared)
    }

    /// On a package load of the evaluator's pool ([`EvalAdoption`]): the
    /// finished speculative preparation of the group `id`, which the
    /// coordinator has not prepared yet, to use instead of stopping at the
    /// group's sentinel (docs/EVALUATOR.md "Extensions on the pool"). The
    /// group is noted for the load's commit, which prepares it where the
    /// sequential engine's load does — taking and committing the
    /// speculation there — and checks that it is this very preparation
    /// ([`Self::note_committed_roots`]). Used only once the speculation
    /// finished and its lockfile entry is still reusable (checked once per
    /// group, as the commit checks it). `None` elsewhere.
    fn eval_adopt_group(&self, id: &str) -> Option<&Arc<PreparedOrdinary>> {
        if !eval_adopting() || !crate::repository_demand::no_demand_active() {
            return None;
        }
        let allowed = EVAL_ALLOWED.with(|limit| {
            limit
                .borrow()
                .as_ref()
                .is_none_or(|allowed| allowed.iter().any(|group| group == id))
        });
        if !allowed {
            return None;
        }
        let verdict = lock_ignoring_poison(&self.state.eval_adoptable)
            .get(id)
            .copied();
        let adoptable = match verdict {
            Some(adoptable) => adoptable,
            None => {
                // A repository speculation that may use another group's
                // preparation (cold-p7) waits for it as for a dependency.
                if crate::repository_speculation::active() && self.adopting_wait_allowed() {
                    self.wait_for_group_ahead(id);
                }
                let finished = self
                    .state
                    .extension_speculation
                    .finished(id, SPECULATION_WAIT);
                let adoptable = match finished {
                    // Requested now (a group the root module does not use),
                    // running past the wait, or blocked: a later pool round.
                    None => {
                        self.state.extension_speculation.request(id);
                        EVAL_ADOPTIONS[1].fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    // Not reusable from the lockfile: evaluated ahead now
                    // (cold-eval P4b), for a later attempt.
                    Some(false)
                        if self.state.extension_speculation.ineligible(id)
                            && self.request_evaluated_group(id) =>
                    {
                        EVAL_ADOPTIONS[1].fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    // Queued again since (another load requested its
                    // evaluation ahead between the two looks above): no
                    // verdict yet — a `false` here would be final (cold-p7).
                    Some(false) if self.state.extension_speculation.in_flight(id) => {
                        EVAL_ADOPTIONS[1].fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    Some(done) => {
                        if !done {
                            ahead_debug(|| {
                                format!(
                                    "group {id} not adoptable: its speculation finished without an outcome (ineligible {}, ahead {})",
                                    self.state.extension_speculation.ineligible(id),
                                    self.ahead()
                                )
                            });
                        }
                        done && self.eval_adoption_check(id, 0)
                    }
                };
                *lock_ignoring_poison(&self.state.eval_adoptable)
                    .entry(id.to_owned())
                    .or_insert(adoptable)
            }
        };
        if !adoptable {
            EVAL_ADOPTIONS[1].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let prepared = self.speculated_group(id)?;
        {
            let mut used = lock_ignoring_poison(&self.state.eval_used_groups);
            let mut flight = lock_ignoring_poison(&self.state.eval_group_flight);
            if flight.dropped.contains(id) {
                // Prepared otherwise already: its caches were evicted.
                EVAL_ADOPTIONS[1].fetch_add(1, Ordering::Relaxed);
                return None;
            }
            // A repository speculation is no load in flight (cold-p7): it
            // fills no shared cache from the preparation (the `.bzl` cache
            // is the loads'; its ignored subdirectories are never shared,
            // `ignored_subdirectories`), and an outcome it holds is checked
            // against the group's commit (`commit_adopting`) — a group
            // prepared otherwise while it runs only drops its outcome.
            let counted = crate::repository_speculation::active()
                || EVAL_FLIGHT.with(|own| {
                    let mut own = own.borrow_mut();
                    if own.iter().any(|(group, _)| group == id) {
                        return true;
                    }
                    own.push((id.to_owned(), Arc::clone(&self.state.eval_group_flight)));
                    false
                });
            if !counted {
                *flight.inflight.entry(id.to_owned()).or_default() += 1;
            }
            if used.insert(id.to_owned()) {
                self.state.eval_used.store(true, Ordering::SeqCst);
            }
        }
        note_eval_group(id);
        EVAL_ADOPTIONS[0].fetch_add(1, Ordering::Relaxed);
        Some(prepared)
    }

    /// The group `id` was prepared as `prepared` where the walk prepares
    /// it: when the evaluator's pool used another (speculative)
    /// preparation of it — an attempt discarded since, or one whose commit
    /// is the mismatch ([`Self::check_eval_group`]) —, what the pool loaded
    /// from that preparation's repositories leaves the shared caches (the
    /// `.bzl` modules and their loaders, the ignored subdirectories): the
    /// walk loads them from this one.
    fn evict_dropped_group(&self, id: &str, prepared: &Arc<PreparedOrdinary>) {
        // No fast path on `eval_used`: a load that saw the group unprepared
        // may adopt it right now; the mark below, under the locks
        // adoption takes, closes that window.
        let used = {
            let mut used_groups = lock_ignoring_poison(&self.state.eval_used_groups);
            // Once (prepared now: a memo hit finds its root slot from here
            // on).
            let was_used = used_groups.remove(id);
            let used = self.speculated_group(id);
            if used.is_some_and(|used| Arc::ptr_eq(used, prepared)) {
                return;
            }
            // Dropped (or never finished): no load adopts it from now on,
            // and one adopting it now could fill the caches after the
            // eviction below.
            let mut flight = lock_ignoring_poison(&self.state.eval_group_flight);
            flight.dropped.insert(id.to_owned());
            if flight.inflight.get(id).is_some_and(|count| *count > 0) {
                note_eval_adoption_mismatch(|| {
                    self.eval_mismatch_message(id, format!(
                        "the module extension group {id} was prepared otherwise while a pool load was using its speculative preparation"
                    ))
                });
            }
            match used {
                Some(used) if was_used => used,
                _ => return,
            }
        };
        let repositories: BTreeSet<String> = used
            .repositories
            .values()
            .map(|repository| repository.canonical_name.clone())
            .collect();
        self.state.build_bzl.evict_repositories(&repositories);
        self.state
            .ignored
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|repository, _| !repositories.contains(repository));
        self.state
            .repo_args
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|repository, _| !repositories.contains(repository));
    }

    /// The speculative preparation of the group `id` (its lockfile entry
    /// `entry`) was dropped at its commit: the recorded input that changed
    /// since, if one did — the message of a pool's use of it that can no
    /// longer stand ([`Self::check_eval_group`]). Looked at without
    /// demanding or observing anything.
    fn note_drop_reason(
        &self,
        id: &str,
        group: &repository_catalog::OrdinaryGroup,
        entry: &crate::lockfile::Json,
    ) {
        use crate::lockfile::Json;
        use crate::lockfile_extensions as lx;
        let inputs = match lx::member(entry, "recordedInputs") {
            Some(Json::Array(inputs)) => inputs.clone(),
            _ => return,
        };
        let reason = crate::observed_fs::discard(|| {
            let _guard = crate::repository_demand::no_demand();
            lx::outdated_input(&inputs, &LockInputProbe(self))
        });
        if let Some(reason) = reason {
            lock_ignoring_poison(&self.state.drop_reasons).insert(
                id.to_owned(),
                format!("{}%{} ({reason})", group.label, group.symbol),
            );
        }
    }

    /// The fail-closed message of a pool's use of the group `id` whose
    /// speculative preparation could not stand at its commit.
    fn eval_mismatch_message(&self, id: &str, internal: String) -> String {
        match lock_ignoring_poison(&self.state.drop_reasons).get(id) {
            Some(reason) => format!(
                "{EVAL_INPUT_CHANGED}a recorded input of the module extension {reason} changed during the command after the analysis had used the extension's result; rerun the command"
            ),
            None => internal,
        }
    }

    /// The group `id`, which an evaluator's pool load used speculatively,
    /// is prepared here: where the sequential engine's load prepares it
    /// ([`Self::note_committed_roots`]).
    fn commit_eval_group(&self, id: &str) {
        let Ok(runtime) = self.direct_runtime() else {
            return;
        };
        if runtime
            .ordinary
            .get(id)
            .and_then(DemandSlot::ready)
            .is_none()
        {
            EVAL_ADOPTIONS[2].fetch_add(1, Ordering::Relaxed);
        }
        // The preparation must be the very one the load used (a group the
        // walk prepared otherwise, or one that failed, is the mismatch).
        let prepared = self.evaluate_ordinary_group(id).ok();
        self.check_eval_group(id, prepared);
    }

    /// The group `id` was prepared as `prepared` (`None`: it failed): when
    /// the evaluator's pool used its speculative preparation, it must be
    /// that very one ([`EVAL_ADOPTION_MISMATCH`] otherwise).
    fn check_eval_group(&self, id: &str, prepared: Option<&PreparedOrdinary>) {
        let same = prepared.is_some_and(|prepared| {
            self.speculated_group(id)
                .is_some_and(|used| std::ptr::eq(prepared, &**used))
        });
        if !same {
            note_eval_adoption_mismatch(|| {
                self.eval_mismatch_message(id, format!(
                    "the module extension group {id} the pool loaded with its speculative preparation was prepared otherwise where the walk prepares it"
                ))
            });
        }
    }

    /// The extension group whose preparation the no-demand sentinel
    /// `sentinel` of an evaluator's pool load names, when that group is
    /// being prepared speculatively (requested by the load): the pool's
    /// lane waits for it ([`Self::wait_eval_group`]) and the load runs
    /// again.
    pub(crate) fn eval_group_blocker<'a>(&self, sentinel: &'a str) -> Option<&'a str> {
        let id = self.speculated_group_blocker(sentinel)?;
        let pool = &self.state.extension_speculation;
        let pending = (pool.finished(id, std::time::Duration::ZERO).is_none()
            || (pool.ineligible(id) && self.evaluated_ahead_possible()))
            && !lock_ignoring_poison(&self.state.eval_adoptable).contains_key(id);
        pending.then_some(id)
    }

    /// The repository whose root the no-demand sentinel `sentinel` of an
    /// evaluator's pool load names, when repository speculation may
    /// execute it ahead for the load: a local rule (not while local
    /// executions are captured for replay), or a repository of a group the
    /// pool uses speculatively (a non-local one also while they are:
    /// nothing of it is replayed; cold-eval). The pool's lane has it speculated
    /// ([`Self::wait_eval_local`]) and the load runs again. Its execution
    /// publishes the root only when it printed nothing (else the
    /// sequential pass commits it at its demand, as any speculation's); a
    /// local one that calls `execute()` is never speculated.
    pub(crate) fn eval_local_blocker<'a>(&self, sentinel: &'a str) -> Option<&'a str> {
        if !self.state.speculation.accepting() {
            return None;
        }
        let canonical = sentinel_repository(sentinel)?;
        let runtime = self.direct_runtime().ok()?;
        // (Eligible, a local rule.)
        let (eligible, local) = match runtime.catalog.repositories.get(canonical) {
            Some(entry) => {
                let local = runtime
                    .groups
                    .get(&entry.group_id)
                    .and_then(DemandSlot::ready)
                    .is_some_and(|prepared| prepared.definition.local);
                (local, local)
            }
            None => {
                let (prefix, name) = canonical.rsplit_once('+')?;
                let id = runtime.catalog.ordinary_routes.get(prefix)?;
                match runtime.ordinary.get(id).and_then(DemandSlot::ready) {
                    Some(prepared) => {
                        let local = prepared.repositories.get(name)?.definition.local;
                        (local, local)
                    }
                    // A repository of a group the pool uses speculatively:
                    // its speculation may use the group too.
                    None => self
                        .speculated_group(id)
                        .and_then(|prepared| prepared.repositories.get(name))
                        .map_or((false, false), |repository| {
                            (true, repository.definition.local)
                        }),
                }
            }
        };
        // No local rule runs ahead while local executions are captured for
        // replay (a non-local one may: nothing of it is replayed).
        if local && self.replay_capturing() {
            return None;
        }
        (eligible
            && !lock_ignoring_poison(&self.state.eval_local).contains(canonical)
            && !lock_ignoring_poison(&self.state.eval_local_refused).contains(canonical))
        .then_some(canonical)
    }

    /// The pool's lane: execute the repository `canonical` speculatively
    /// ([`Self::eval_local_blocker`]), waiting (at most a few seconds) for
    /// it. When it is blocked on a registry module's root, that root (to
    /// materialize on the lane, then call again).
    pub(crate) fn wait_eval_local(
        &self,
        canonical: &str,
        deadline: std::time::Instant,
    ) -> Option<String> {
        // One that called `execute()` never runs ahead: not queued again.
        if lock_ignoring_poison(&self.state.eval_local_refused).contains(canonical) {
            return None;
        }
        lock_ignoring_poison(&self.state.eval_local).insert(canonical.to_owned());
        let mut blocked = None;
        for _ in 0..2 {
            self.state.speculation.request_again(canonical);
            blocked = self.state.speculation.wait_settled(
                canonical,
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
            // One started before the pool asked for it (an ordinary
            // speculation, without the pool's adoption) may be blocked on
            // a group whose speculative preparation the adoption uses:
            // queued once more, now adopting.
            let adoptable = blocked.as_deref().is_some_and(|error| {
                self.speculated_group_blocker(error)
                    .is_some_and(|id| self.speculated_group(id).is_some())
            });
            if !adoptable {
                break;
            }
        }
        // (Looked up without preparing anything: this is the lane's thread,
        // which may demand — a group prepared here would be prepared out of
        // the walk's order.)
        let published = self
            .direct_runtime()
            .ok()
            .and_then(|runtime| runtime.root_slot(canonical))
            .is_some_and(|slot| slot.ready().is_some())
            || self.speculated_root_ready(&format!(
                "{}: runtime {}:repository:{canonical} is unfetched",
                crate::repository_demand::NEEDS_REPOSITORY,
                self.state.runtime_id
            ));
        if published {
            EVAL_ADOPTIONS[3].fetch_add(1, Ordering::Relaxed);
        }
        blocked
    }

    /// The pool's lane, ahead of [`Self::wait_eval_local`]: the
    /// speculative execution of the local repository `canonical` a queued
    /// blocker waits for, requested now (once).
    pub(crate) fn request_eval_local(&self, canonical: &str) {
        // (A local rule never executes ahead while local executions are
        // captured for replay: `eval_local_scope` refuses it.)
        if lock_ignoring_poison(&self.state.eval_local_refused).contains(canonical)
            || self.eval_local_requested(canonical)
            || !lock_ignoring_poison(&self.state.eval_local_ahead).insert(canonical.to_owned())
        {
            return;
        }
        self.state.speculation.request_again(canonical);
    }

    /// Whether the speculation of `canonical` may use the finished
    /// speculative preparation of another extension group
    /// ([`Self::note_blocked_on_group`]).
    fn adopting(&self, canonical: &str) -> bool {
        lock_ignoring_poison(&self.state.adopting_ahead).contains(canonical)
    }

    /// Whether this repository speculation's thread uses another group's
    /// speculative preparation for a speculation blocked on a group before
    /// (cold-p7): it waits for that preparation.
    fn adopting_wait_allowed(&self) -> bool {
        self.ahead() && adopting_enabled() && ADOPTING_SPECULATION.with(std::cell::Cell::get)
    }

    /// On a repository speculation's thread ([`Self::adopting_wait_allowed`]):
    /// the speculative preparation of the group `id` is requested
    /// (evaluated ahead when it may be) and waited for at most
    /// [`DEPENDENCY_WAIT`] while it is queued, runs or is blocked, the
    /// speculation's worker parked meanwhile; a speculation that cannot
    /// park does not wait.
    fn wait_for_group_ahead(&self, id: &str) {
        self.request_eval_group(id);
        let deadline = std::time::Instant::now() + DEPENDENCY_WAIT;
        let started = std::time::Instant::now();
        let finished = self.state.speculation.parked(|| {
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let pool = &self.state.extension_speculation;
                if pool
                    .finished_waiting(id, left.min(DEPENDENCY_POLL), true)
                    .is_some()
                {
                    break true;
                }
                // Blocked: what it waits for is requested ahead by its job;
                // retried once that is ready.
                if left <= DEPENDENCY_POLL
                    || crate::repository_speculation::cancelled()
                    || (pool.blocked_on(id).is_none() && !pool.in_flight(id))
                {
                    break false;
                }
            }
        });
        ahead_debug(|| {
            format!(
                "repository speculation waited {} ms for the group {id}: finished {finished:?}",
                started.elapsed().as_millis()
            )
        });
    }

    /// Whether each group (`EVAL_GROUP_KEY` keys) is still only prepared
    /// speculatively, or was committed as that very preparation: a
    /// repository speculation that used them may publish (cold-p7,
    /// [`Self::count_root`]). One prepared otherwise, or dropped, holds its
    /// outcome instead (dropped at the demand, `commit_adopting`).
    fn groups_still_speculated(&self, flight: &GroupFlight, keys: &[String]) -> bool {
        let Ok(runtime) = self.direct_runtime() else {
            return false;
        };
        keys.iter()
            .filter_map(|key| key.strip_prefix(EVAL_GROUP_KEY))
            .all(|id| {
                let Some(used) = self.speculated_group(id) else {
                    return false;
                };
                !flight.dropped.contains(id)
                    && runtime
                        .ordinary
                        .get(id)
                        .and_then(DemandSlot::ready)
                        .is_none_or(|prepared| Arc::ptr_eq(prepared, used))
            })
    }

    /// The ordinary extension group that generates `canonical`, if any.
    fn ordinary_group_id(&self, canonical: &str) -> Option<&str> {
        let runtime = self.direct_runtime().ok()?;
        if runtime.catalog.repositories.contains_key(canonical) {
            return None;
        }
        let (prefix, _) = canonical.rsplit_once('+')?;
        runtime
            .catalog
            .ordinary_routes
            .get(prefix)
            .map(String::as_str)
    }

    /// The speculation of `canonical` was blocked on `sentinel` while the
    /// evaluator's phase 1 runs on its pool (cold-p7, docs/EVALUATOR.md
    /// "cold-p7"): when that names an extension group's preparation, its
    /// next attempts may use the group's finished speculative preparation
    /// (evaluated ahead: [`Self::request_blocker_ahead`]), and it is queued
    /// again once that preparation finished
    /// ([`Self::retry_adopting_speculations`]). Likewise when it names a
    /// repository of a group prepared speculatively (cold-p7-v2): only an
    /// attempt that used that preparation (an evaluator's pool load asked
    /// for it, `eval_local_requested`) stops there, and the root is
    /// published into that preparation's slot, which the generic retry
    /// ([`Self::sentinel_ready`], the coordinator's slots) never looks at —
    /// so it is queued again when the root is published there
    /// ([`Self::speculated_root_ready`]), not left blocked until the pool's
    /// lane asks for it, one after another (~/code's slow cold mode: the go
    /// SDK late, `go_repository_cache` blocked on it while ~200 `go_deps`
    /// speculations stopped on `go_repository_cache`). Scheduling only: an
    /// outcome that used another group is committed at the coordinator's
    /// demand, after that group's commit ([`Self::commit_adopting`]).
    fn note_blocked_on_group(&self, canonical: &str, sentinel: &str, adopted: bool) {
        if !self.ahead() || !adopting_enabled() {
            return;
        }
        let on_group = self.speculated_group_blocker(sentinel).is_some();
        // A stop at a root counts only for an attempt that adopted: one
        // that did not stopped at the coordinator's slot of a group it may
        // have prepared otherwise (the speculative preparation outlives the
        // commit), so recording it would turn on adoption for it (review).
        if !on_group && !adopted {
            return;
        }
        if !on_group
            && !sentinel_repository(sentinel)
                .and_then(|repository| self.ordinary_group_id(repository))
                .is_some_and(|id| self.speculated_group(id).is_some())
        {
            return;
        }
        lock_ignoring_poison(&self.state.adopting_ahead).insert(canonical.to_owned());
    }

    /// Queue again the blocked repository speculations that may use the
    /// speculative preparation of another group
    /// ([`Self::note_blocked_on_group`]) whose blocker is ready for them now:
    /// that group's speculative preparation finished (and the pool may
    /// still use it), or a root was published into it.
    fn retry_adopting_speculations(&self) {
        // (Held across the retry, not cloned: locked before the pool's
        // state, never after it.)
        let adopting = lock_ignoring_poison(&self.state.adopting_ahead);
        if adopting.is_empty() {
            return;
        }
        self.state.speculation.retry_named(&|name, blocked| {
            if !adopting.contains(name) {
                return false;
            }
            let group = self.speculated_group_blocker(blocked).is_some_and(|id| {
                self.speculated_group(id).is_some()
                    && lock_ignoring_poison(&self.state.eval_adoptable).get(id) != Some(&false)
            });
            let root = !group && self.speculated_root_ready(blocked);
            if root {
                ahead_debug(|| {
                    format!(
                        "repository speculation {name} queued again: the root it stopped at is published into its group's speculative preparation ({})",
                        sentinel_repository(blocked).unwrap_or_default()
                    )
                });
            }
            group || root
        });
    }

    /// The registry module root at the end of the chain of blocked
    /// repository speculations a pool load's `sentinel` starts (cold-p7):
    /// the load needs a repository whose speculation is blocked on another
    /// repository's, … whose speculation is blocked on an unmaterialized
    /// registry module root. The pool's lane materializes that root for
    /// the load as it materializes one the load or a local repository it
    /// waits for needs directly (`lane_root`; what it writes and observes
    /// is the load's), and the speculations go on. `None` otherwise.
    pub(crate) fn chained_module_root_blocker(&self, sentinel: &str) -> Option<String> {
        if !self.ahead() || !adopting_enabled() {
            return None;
        }
        let mut current = sentinel_repository(sentinel)?.to_owned();
        let mut seen = BTreeSet::new();
        // (A chain the sequential engine reports as a cycle ends here.)
        while seen.insert(current.clone()) && seen.len() <= 8 {
            let blocked = self
                .state
                .speculation
                .wait_settled(&current, std::time::Duration::ZERO)?;
            if let Some(next) = sentinel_repository(&blocked) {
                current = next.to_owned();
                continue;
            }
            let start = blocked.find(crate::repository_demand::NEEDS_REPOSITORY)?;
            let name = blocked[start + crate::repository_demand::NEEDS_REPOSITORY.len()..]
                .strip_prefix(": repository @@")?
                .split_once(" is unfetched")?
                .0;
            let blocker = format!(
                "{}: repository @@{name}",
                crate::repository_demand::NEEDS_REPOSITORY
            );
            let materialized = self.sentinel_ready(&format!("{blocker} is unfetched"));
            ahead_debug(|| {
                format!(
                    "a pool load left on {current}'s chain ends at the registry root {name} (materialized {materialized})"
                )
            });
            return (!materialized).then_some(blocker);
        }
        None
    }

    /// A load of the evaluator's pool is left to the sequential pass on
    /// `sentinel` (cold-p7): what it waits for is requested ahead once
    /// more — an extension group's evaluation ahead, or, for a repository
    /// whose speculation is blocked on a group's preparation, that group's,
    /// the speculation then using it ([`Self::note_blocked_on_group`]).
    /// Scheduling only; the load itself still runs in the sequential pass.
    pub(crate) fn request_left_ahead(&self, sentinel: &str) {
        if !self.ahead() || !adopting_enabled() {
            return;
        }
        if let Some(id) = self.speculated_group_blocker(sentinel) {
            self.request_eval_group(id);
            return;
        }
        let Some(canonical) = sentinel_repository(sentinel) else {
            return;
        };
        let Some(blocked) = self
            .state
            .speculation
            .wait_settled(canonical, std::time::Duration::ZERO)
        else {
            return;
        };
        if let Some(id) = self.speculated_group_blocker(&blocked) {
            self.note_blocked_on_group(canonical, &blocked, false);
            self.request_eval_group(id);
            self.retry_adopting_speculations();
        }
    }

    /// The pool's lane, ahead of [`Self::wait_eval_group`]: the speculative
    /// preparation of the group `id` a queued blocker waits for.
    pub(crate) fn request_eval_group(&self, id: &str) {
        if !self.request_evaluated_group(id) {
            self.state.extension_speculation.request(id);
        }
    }

    /// While the returned guard lives, the evaluator's phase 1 runs on its
    /// pool, and what its loads and speculations wait for is prepared ahead
    /// (cold-eval: extensions evaluated ahead, chained requests, dependency
    /// waits). Before it (the target pattern phase) and after, speculations
    /// behave as before.
    pub(crate) fn ahead_scope(&self) -> AheadScope<'_> {
        let previous = self.state.ahead.swap(true, Ordering::SeqCst);
        AheadScope(self, previous)
    }

    fn ahead(&self) -> bool {
        self.state.ahead.load(Ordering::Relaxed)
    }

    /// Whether a speculative extension preparation may evaluate the
    /// extension ahead of its sequential position when no lockfile entry is
    /// reusable (cold-eval P4b): its result is recorded at the commit, so
    /// only with a lockfile that writes (and not in a publication proof);
    /// `BAZEL_RS_EVAL_EXTENSIONS_AHEAD=0` switches it off.
    fn evaluated_ahead_possible(&self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            // snapshot-unrecorded: a scheduling switch; the commit's output, lockfile and recording are the same either way.
            std::env::var_os("BAZEL_RS_EVAL_EXTENSIONS_AHEAD").is_none_or(|value| value != "0")
        });
        *ON && !self.state.publication_proof
            && !self.state.eval_only.load(Ordering::Relaxed)
            && self
                .state
                .options
                .registry_session
                .session()
                .is_some_and(|session| session.mode().writes())
    }

    /// The group `id` may be evaluated ahead from now on: its speculation
    /// is queued again if its last attempt was ineligible (or requested if
    /// it never was). Whether evaluations ahead are possible at all
    /// ([`Self::evaluated_ahead_possible`]); when they are not, nothing
    /// changes.
    fn request_evaluated_group(&self, id: &str) -> bool {
        if !self.evaluated_ahead_possible() || !self.ahead() {
            return false;
        }
        lock_ignoring_poison(&self.state.eval_evaluable).insert(id.to_owned());
        self.state
            .extension_speculation
            .request_evaluated(id, &|blocked| self.extension_sentinel_ready(blocked));
        true
    }

    /// Whether the speculative preparation of `id` may evaluate its
    /// extension ([`Self::request_evaluated_group`]).
    fn extension_evaluable(&self, id: &str) -> bool {
        lock_ignoring_poison(&self.state.eval_evaluable).contains(id)
    }

    /// The repository whose root the no-demand sentinel `sentinel` of an
    /// evaluator's pool load names, when it is a non-local direct or
    /// extension-generated repository whose group is prepared (or a
    /// direct one) and whose repository speculation may still publish
    /// its root (docs/EVALUATOR.md "Repositories ahead of the sequential
    /// pass", cold-eval P4a): the load waits for that speculation instead
    /// of the sequential pass, and runs again on the pool once it settled.
    /// A published root then serves the load's reuse-only probe as any
    /// speculation's does (it counts where the tape replays the load); one
    /// that printed, failed or is blocked leaves the load to the sequential
    /// pass, which commits or executes it at its demand.
    pub(crate) fn eval_fetch_blocker<'a>(&self, sentinel: &'a str) -> Option<&'a str> {
        if !self.state.speculation.accepting() {
            return None;
        }
        let canonical = sentinel_repository(sentinel)?;
        let runtime = self.direct_runtime().ok()?;
        let local = match runtime.catalog.repositories.get(canonical) {
            Some(entry) => {
                runtime
                    .groups
                    .get(&entry.group_id)
                    .and_then(DemandSlot::ready)?
                    .definition
                    .local
            }
            None => {
                let (prefix, name) = canonical.rsplit_once('+')?;
                let id = runtime.catalog.ordinary_routes.get(prefix)?;
                runtime
                    .ordinary
                    .get(id)
                    .and_then(DemandSlot::ready)?
                    .repositories
                    .get(name)?
                    .definition
                    .local
            }
        };
        // (The slot looked up without preparing anything.)
        if local || runtime.root_slot(canonical)?.evaluating() {
            return None;
        }
        // Requested by the load already (`fetch_blocked_ahead`).
        self.state.speculation.request(canonical);
        self.state
            .speculation
            .may_publish(canonical)
            .then_some(canonical)
    }

    /// The pool's lane: wait (at most until `deadline`) for the repository
    /// speculation of `canonical` an [`Self::eval_fetch_blocker`] names.
    pub(crate) fn wait_eval_fetch(&self, canonical: &str, deadline: std::time::Instant) {
        self.state.speculation.request(canonical);
        let _ = self.state.speculation.wait_settled(
            canonical,
            deadline.saturating_duration_since(std::time::Instant::now()),
        );
    }

    /// Whether the registry module root of `repository` is being warmed
    /// (crate::module_root_warm).
    pub(crate) fn root_warming(&self, repository: &str) -> bool {
        self.state.root_warmer.warming(repository)
    }

    /// Whether the repository speculation of `canonical` is queued or runs
    /// (the serving pool's lane takes a blocker waiting for it only once it
    /// is not).
    pub(crate) fn speculation_in_flight(&self, canonical: &str) -> bool {
        self.state.speculation.in_flight(canonical)
    }

    /// The serving pool's lane holds the local blocker of `canonical`
    /// ([`Self::eval_local_blocker`]) whose speculation is blocked with
    /// attempts left, on what is ready now: queued again (cold-p7), so that the lane — the
    /// sequential pass's thread — takes the blocker once that attempt
    /// settled instead of queuing it itself and waiting for it
    /// ([`Self::wait_eval_local`]). Whether it was queued. Scheduling only:
    /// `wait_eval_local` would queue the same attempt.
    pub(crate) fn requeue_blocked_local(&self, canonical: &str) -> bool {
        // Only once what it is blocked on is there (a group prepared, also
        // speculatively, a root published): another attempt would block
        // again at once, spending its attempts on the lane's polls.
        adopting_enabled()
            && !lock_ignoring_poison(&self.state.eval_local_refused).contains(canonical)
            && self
                .state
                .speculation
                .wait_settled(canonical, std::time::Duration::ZERO)
                .is_some_and(|blocked| self.extension_sentinel_ready(&blocked))
            && self.state.speculation.requeue_blocked(canonical)
    }

    /// Whether the speculative preparation of the group `id` a pool load
    /// waits for (or the group's it is blocked on) is queued or runs.
    pub(crate) fn extension_speculation_in_flight(&self, id: &str) -> bool {
        let pool = &self.state.extension_speculation;
        if pool.in_flight(id) {
            return true;
        }
        pool.blocked_on(id)
            .is_some_and(|blocked| match self.speculated_group_blocker(&blocked) {
                Some(other) => pool.in_flight(other),
                None => sentinel_repository(&blocked)
                    .is_some_and(|canonical| self.state.speculation.in_flight(canonical)),
            })
    }

    /// The pool's lane: wait (at most a few seconds) for the speculative
    /// preparation of the group `id` an evaluator's pool load waits for.
    pub(crate) fn wait_eval_group(&self, id: &str, deadline: std::time::Instant) -> Option<String> {
        let wait = || deadline.saturating_duration_since(std::time::Instant::now());
        self.request_eval_group(id);
        for _ in 0..4 {
            let _ = self
                .state
                .extension_speculation
                .finished_waiting(id, wait(), true);
            let blocked = self.state.extension_speculation.blocked_on(id)?;
            if let Some(other) = self.speculated_group_blocker(&blocked) {
                // Another group's preparation: prepared ahead too.
                let other = other.to_owned();
                self.request_eval_group(&other);
                let _ = self
                    .state
                    .extension_speculation
                    .finished_waiting(&other, wait(), true);
            } else if let Some(canonical) = sentinel_repository(&blocked) {
                // A local repository (or one of a group used
                // speculatively): executed ahead as for a pool load; a
                // non-local one of a prepared group: its speculation
                // (cold-eval P4a).
                let local = self.eval_local_blocker(&blocked).is_some()
                    || self.eval_local_requested(canonical);
                let canonical = canonical.to_owned();
                if local {
                    if let Some(error) = self.wait_eval_local(&canonical, deadline) {
                        return Some(error);
                    }
                } else if self.eval_fetch_blocker(&blocked).is_some() {
                    self.wait_eval_fetch(&canonical, deadline);
                } else {
                    return None;
                }
            } else {
                // A registry module's root: the lane materializes it.
                return Some(blocked);
            }
            self.retry_extension_speculations();
            self.state.extension_speculation.retry_blocked(id);
        }
        None
    }

    /// Whether the finished speculation of the group `id` would commit as
    /// it is ([`Self::commit_extension_speculation`]'s check, without its
    /// effects: no hidden-lockfile consultation, nothing printed or
    /// observed): its lockfile entry is still the reusable one it reused,
    /// and the groups it used are prepared as that very preparation or can
    /// be used the same way.
    fn eval_adoption_check(&self, id: &str, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let Ok(runtime) = self.direct_runtime() else {
            return false;
        };
        let (Some(group), Some(prepared)) = (
            runtime.catalog.ordinary_groups.get(id),
            self.speculated_group(id),
        ) else {
            return false;
        };
        let Some((lock, adopted, registry_roots)) =
            self.state.extension_speculation.with_done(id, |outcome| {
                (
                    outcome.lock.clone(),
                    outcome.adopted.clone(),
                    outcome.registry_roots.clone(),
                )
            })
        else {
            return false;
        };
        // The commit's root check (`commit_extension_speculation`): a
        // registry module root materialized already must be the tree the
        // speculation used (one not materialized yet is the commit's to
        // check: it materializes it there, and a difference is the
        // mismatch).
        let materialized = self.state.registry_roots.get();
        let same_roots = registry_roots.iter().all(|(name, used)| {
            match materialized
                .and_then(|roots| roots.get(name))
                .and_then(OnceLock::get)
            {
                Some(Ok(root)) => root == used,
                Some(Err(_)) => false,
                None => true,
            }
        });
        if !same_roots {
            return false;
        }
        for (used, preparation) in &adopted {
            let ready = runtime.ordinary.get(used).and_then(DemandSlot::ready);
            let same = match ready {
                Some(ready) => Arc::ptr_eq(ready, preparation),
                None => {
                    self.speculated_group(used)
                        .is_some_and(|speculated| Arc::ptr_eq(speculated, preparation))
                        && self
                            .state
                            .extension_speculation
                            .finished(used, SPECULATION_WAIT)
                            == Some(true)
                        && self.eval_adoption_check(used, depth + 1)
                }
            };
            if !same {
                return false;
            }
        }
        let sentinels = crate::repository_demand::sentinels_raised();
        let checked = {
            let _active = crate::extension_speculation::enter();
            let console = crate::ui::DeferredConsole::start();
            let (checked, _) = crate::observed_fs::capture_detached(|| {
                match &lock.evaluated {
                Some(evaluated) => self
                    .evaluated_commit_check(group, &lock, evaluated, &prepared.loaded)
                    .is_some(),
                None => self
                    .extension_lock(group, &lock.definition, &prepared.loaded, lock.factors.clone())
                    .ok()
                    .flatten()
                    .is_some_and(|checked| {
                        matches!(self.reusable_lock_entry(&checked), Ok(Some(entry)) if entry == lock.entry)
                    }),
            }
            });
            checked && console.finish().is_empty()
        };
        SPECULATIVE_ROOTS.with(|roots| roots.borrow_mut().clear());
        let sentinel = crate::repository_demand::sentinels_raised() != sentinels;
        ahead_debug(|| {
            format!(
                "adoption check of {id}: checked {checked}, sentinel {sentinel}, evaluated {}",
                lock.evaluated.is_some()
            )
        });
        checked && !sentinel
    }

    /// One speculative preparation of the extension group `id` on a worker
    /// (crate::extension_speculation): the coordinator's preparation in
    /// no-demand + reuse-only mode, holding back everything it would make
    /// visible ([`ExtensionOutcome`]).
    fn extension_speculation_job(
        &self,
        id: &str,
    ) -> crate::extension_speculation::Finished<ExtensionOutcome> {
        use crate::extension_speculation::Finished;
        let _guard = crate::repository_demand::no_demand();
        let _reuse = crate::repository_demand::reuse_only();
        let _ = crate::repository_demand::take_order_dependent();
        if self.state.eval_only.load(Ordering::Relaxed) {
            return Finished::Failed;
        }
        let Ok(runtime) = self.direct_runtime() else {
            return Finished::Failed;
        };
        let (Some(group), Some(slot)) = (
            runtime.catalog.ordinary_groups.get(id),
            runtime.ordinary.get(id),
        ) else {
            return Finished::Failed;
        };
        // Prepared, or being prepared by the coordinator (never two
        // evaluations of one extension at once: they share its working
        // directory).
        if slot.ready().is_some() || slot.evaluating() {
            return Finished::Failed;
        }
        let sentinels = crate::repository_demand::sentinels_raised();
        let evaluable = self.extension_evaluable(id) && self.evaluated_ahead_possible();
        let _span = crate::timeline::span("extension-speculation", || {
            if evaluable {
                format!("{id} (may evaluate)")
            } else {
                id.to_owned()
            }
        });
        struct Ahead(bool);
        impl Drop for Ahead {
            fn drop(&mut self) {
                EVALUATE_AHEAD.with(|ahead| ahead.set(self.0));
            }
        }
        let _ahead = Ahead(EVALUATE_AHEAD.with(|ahead| ahead.replace(evaluable)));
        SPECULATIVE_ROOTS.with(|roots| roots.borrow_mut().clear());
        ADOPTED.with(|adopted| *adopted.borrow_mut() = (Vec::new(), false));
        FAILED_AHEAD.with(|failed| failed.borrow_mut().take());
        let console = crate::ui::DeferredConsole::start();
        let unit = UnitRoots::record();
        let mut lock = None;
        let (((result, observations), definitions), held) =
            crate::download_warnings::collect(|| {
                crate::loading::speculative_definitions(|| {
                    crate::observed_fs::capture_detached(|| {
                        self.compute_ordinary(id, runtime, group, Some(&mut lock))
                    })
                })
            });
        // Released unless the outcome is kept (then its commit decides).
        let mut held = ReleaseWarnings(Some(held));
        let obtained = unit.finish();
        let output = console.finish();
        let registry_roots =
            SPECULATIVE_ROOTS.with(|roots| std::mem::take(&mut *roots.borrow_mut()));
        let (adopted, wrote_before) =
            ADOPTED.with(|adopted| std::mem::take(&mut *adopted.borrow_mut()));
        let order_dependent = crate::repository_demand::take_order_dependent();
        let prepared = match result {
            Err(error)
                if !order_dependent
                    && crate::repository_demand::is_needs_repository(&error)
                    && error.contains(" is unfetched") =>
            {
                // A group it needs is prepared ahead too (evaluated ahead
                // when this one may be).
                if let Some(blocker) = self.speculated_group_blocker(&error) {
                    if !(evaluable && self.request_evaluated_group(blocker)) {
                        self.state.extension_speculation.request(blocker);
                    }
                } else if evaluable {
                    // A repository its evaluation reads: executed ahead
                    // (published, it is retried at once) — one of a group
                    // prepared speculatively with that preparation, as for
                    // a pool load (`eval_local_blocker`) —, or a registry
                    // module root warmed.
                    self.request_blocker_ahead(&error);
                }
                ahead_debug(|| {
                    format!("extension speculation {id} (evaluable {evaluable}) blocked: {error}")
                });
                return Finished::Blocked(error);
            }
            Err(error) if error == INELIGIBLE => {
                ahead_debug(|| {
                    format!("extension speculation {id} (evaluable {evaluable}) ineligible")
                });
                return Finished::Ineligible;
            }
            Err(error) => {
                let failed = FAILED_AHEAD.with(|failed| failed.borrow_mut().take());
                ahead_debug(|| {
                    format!(
                        "extension speculation {id} (evaluable {evaluable}) failed (order-dependent {order_dependent}, kept {}): {error}",
                        failed.is_some()
                    )
                });
                // The evaluation's own failure, kept for its commit unless a
                // sentinel some lookup swallowed may have caused it or it
                // wrote before using another group.
                if let (Some(lock), false, false, true) = (
                    failed,
                    order_dependent,
                    wrote_before,
                    crate::repository_demand::sentinels_raised() == sentinels,
                ) {
                    return Finished::Done(Box::new(ExtensionOutcome {
                        warnings: held.0.take().unwrap_or_default(),
                        prepared: None,
                        adopted,
                        lock,
                        output,
                        observations,
                        obtained,
                        registry_roots,
                        definitions,
                    }));
                }
                return Finished::Failed;
            }
            Ok(prepared) => prepared,
        };
        // A sentinel some lookup swallowed may have shaped the result, and
        // writes before a group it used would precede that group's commit.
        let has_lock = lock.is_some();
        let (Some(lock), false, false, true) = (
            lock,
            order_dependent,
            wrote_before,
            crate::repository_demand::sentinels_raised() == sentinels,
        ) else {
            ahead_debug(|| {
                format!(
                    "extension speculation {id} (evaluable {evaluable}) not kept: order-dependent {order_dependent}, wrote before {wrote_before}, lock {has_lock}, swallowed sentinel {:?}",
                    (crate::repository_demand::sentinels_raised() != sentinels)
                        .then(crate::repository_demand::last_sentinel)
                        .flatten()
                )
            });
            return Finished::Failed;
        };
        ahead_debug(|| {
            format!(
                "extension speculation {id} done (evaluated {})",
                lock.evaluated.is_some()
            )
        });
        let prepared = Arc::new(prepared);
        // Other speculations may use it now.
        if let Some(slot) = self
            .state
            .speculative_groups
            .get()
            .and_then(|groups| groups.get(id))
        {
            let _ = slot.set(prepared.clone());
        }
        self.retry_extension_speculations();
        self.request_after_group(id);
        self.retry_adopting_speculations();
        Finished::Done(Box::new(ExtensionOutcome {
            warnings: held.0.take().unwrap_or_default(),
            prepared: Some(prepared),
            adopted,
            lock,
            output,
            observations,
            obtained,
            registry_roots,
            definitions,
        }))
    }

    /// The coordinator prepares `group`, which a speculation prepared
    /// already (crate::extension_speculation): it demands the registry
    /// module roots the speculation loaded from, in its order, and checks
    /// the lockfile entry again against the inputs as they are now — the
    /// sequential preparation's root demands and lockfile check, here.
    /// When the roots are the trees the speculation used and the entry is
    /// still the one it reused, what the speculation held back counts
    /// now: its observations, the roots it obtained, its definition `.bzl`
    /// cache entries, the lockfile record and its console output, in that
    /// order. Otherwise `None`: the coordinator prepares the group itself
    /// (what the roots and the check did here it would do the same).
    fn commit_extension_speculation(
        &self,
        group: &repository_catalog::OrdinaryGroup,
        outcome: ExtensionOutcome,
    ) -> Option<Result<Arc<PreparedOrdinary>, String>> {
        let ExtensionOutcome {
            prepared,
            adopted,
            lock: speculated,
            output,
            observations,
            obtained,
            registry_roots,
            definitions,
            warnings: _,
        } = outcome;
        // A root's materialization is the sequential engine's at this load;
        // it prints nothing but download warnings, written as they come.
        let same_roots = registry_roots
            .iter()
            .all(|(name, used)| self.root(name).is_ok_and(|root| root == used));
        if !same_roots {
            return None;
        }
        // The groups it used are prepared where its loads demand them
        // (before it wrote anything): they must be the very preparations
        // it used.
        for (id, used) in &adopted {
            match self.evaluate_ordinary_group(id) {
                Ok(prepared) if std::ptr::eq(prepared, &**used) => {}
                _ => return None,
            }
        }
        if let Some(evaluated) = speculated.evaluated.clone() {
            return self.commit_evaluated_speculation(
                group,
                &speculated,
                &evaluated,
                prepared,
                output,
                observations,
                obtained,
                definitions,
            );
        }
        let prepared = prepared?;
        let console = crate::ui::DeferredConsole::start();
        let checked = self
            .extension_lock(
                group,
                &speculated.definition,
                &prepared.loaded,
                speculated.factors.clone(),
            )
            .ok()
            .flatten()
            .and_then(|lock| match self.reusable_lock_entry(&lock) {
                Ok(Some(entry)) if entry == speculated.entry => Some(lock),
                _ => None,
            });
        // The check prints nothing when the entry is reusable; anything
        // else is the coordinator's own preparation's to print.
        let check_output = console.finish();
        let lock = checked.filter(|_| check_output.is_empty())?;
        self.record_extension_lock(
            &lock,
            Some(&speculated.entry),
            None,
            &prepared.loaded,
            prepared.metadata.as_ref(),
            Vec::new(),
        )
        .ok()?;
        crate::observed_fs::replay_some(observations.as_ref());
        self.note_committed_roots(&obtained);
        crate::loading::commit_speculative_definitions(self, definitions);
        crate::ui::replay(output);
        Some(Ok(prepared))
    }

    /// The sequential engine's lockfile check where it prepares `group`,
    /// for a speculative preparation that evaluated the extension
    /// (`speculated`, `evaluated`; cold-eval P4b): the lockfile state is
    /// the one the evaluation saw, still with no reusable entry (so the
    /// sequential engine evaluates too), and the entry the evaluation
    /// records is current — its digests are the lock's and none of its
    /// recorded inputs (files, directory listings, environment variables,
    /// repository mappings) changed since —, the condition under which the
    /// next command reuses that entry instead of evaluating
    /// (SingleExtensionEvalFunction.tryGettingValueFromLockFile). The lock
    /// state as it is now, or `None`.
    fn evaluated_commit_check(
        &self,
        group: &repository_catalog::OrdinaryGroup,
        speculated: &SpeculatedLock,
        evaluated: &EvaluatedAhead,
        loaded: &loading::LoadedDefinition,
    ) -> Option<ExtensionLock> {
        use crate::lockfile::Json;
        use crate::lockfile_extensions as lx;
        let now = self
            .extension_lock(
                group,
                &speculated.definition,
                loaded,
                speculated.factors.clone(),
            )
            .ok()
            .flatten()?;
        if !now.same(&evaluated.lock) || !matches!(self.reusable_lock_entry(&now), Ok(None)) {
            return None;
        }
        let entry = &speculated.entry;
        let string = |name: &str| match lx::member(entry, name) {
            Some(Json::String(text)) => Some(text.as_str()),
            _ => None,
        };
        if string("bzlTransitiveDigest") != Some(now.bzl_transitive_digest.as_str())
            || string("usagesDigest") != Some(now.usages_digest.as_str())
        {
            return None;
        }
        let inputs = match lx::member(entry, "recordedInputs") {
            Some(Json::Array(inputs)) => inputs.clone(),
            _ => Vec::new(),
        };
        lx::outdated_input(&inputs, &LockInputProbe(self))
            .is_none()
            .then_some(now)
    }

    /// The coordinator prepares `group`, which a speculation prepared by
    /// evaluating its extension (cold-eval P4b): when the sequential
    /// engine's check would evaluate it too and the evaluation's result is
    /// current ([`Self::evaluated_commit_check`], silent), the result counts
    /// here as the coordinator's own evaluation would — its lockfile entry
    /// recorded and re-probed (the analysis snapshot's taints), then what
    /// the speculation held back: its observations, the roots it obtained,
    /// its definition `.bzl` cache entries and its console output, in order.
    /// Otherwise `None`: the coordinator evaluates the extension itself.
    #[allow(clippy::too_many_arguments)]
    fn commit_evaluated_speculation(
        &self,
        group: &repository_catalog::OrdinaryGroup,
        speculated: &SpeculatedLock,
        evaluated: &EvaluatedAhead,
        prepared: Option<Arc<PreparedOrdinary>>,
        output: Vec<crate::ui::Deferred>,
        observations: Option<Arc<crate::observed_fs::Captured>>,
        obtained: Vec<String>,
        definitions: crate::loading::SpeculativeDefinitions,
    ) -> Option<Result<Arc<PreparedOrdinary>, String>> {
        let loaded = match (&prepared, &evaluated.loaded) {
            (Some(prepared), _) => &prepared.loaded,
            (None, Some(loaded)) => loaded,
            (None, None) => return None,
        };
        let console = crate::ui::DeferredConsole::start();
        let checked = self.evaluated_commit_check(group, speculated, evaluated, loaded);
        let check_output = console.finish();
        ahead_debug(|| {
            format!(
                "commit of the evaluation ahead of {}%{}: checked {}, output {}",
                group.label,
                group.symbol,
                checked.is_some(),
                check_output.len()
            )
        });
        let lock = checked.filter(|_| check_output.is_empty())?;
        // A failed evaluation: what the sequential engine's fails with, its
        // taint as its failure leaves it (not re-probed).
        if let Some(failure) = &evaluated.failure {
            drop(EvaluatedTaint {
                detail: Some(evaluated.detail.clone()),
                network: lock_ignoring_poison(&evaluated.network).take(),
                prints: crate::ui::prints_on_this_thread(),
                printed: evaluated.printed,
            });
            crate::observed_fs::replay_some(observations.as_ref());
            self.note_committed_roots(&obtained);
            crate::loading::commit_speculative_definitions(self, definitions);
            crate::ui::replay(output);
            return Some(Err(failure.clone()));
        }
        let prepared = prepared?;
        let recorded = self
            .record_extension_lock(
                &lock,
                None,
                Some(&evaluated.execution),
                &prepared.loaded,
                prepared.metadata.as_ref(),
                evaluated.specs.clone(),
            )
            .ok()?;
        // The very entry the evaluation computed (the same inputs); else
        // the coordinator evaluates and records again.
        let entry = recorded.filter(|entry| *entry == speculated.entry)?;
        let taint = EvaluatedTaint {
            detail: Some(evaluated.detail.clone()),
            network: lock_ignoring_poison(&evaluated.network).take(),
            prints: crate::ui::prints_on_this_thread(),
            printed: evaluated.printed,
        };
        taint.reprobe(
            self,
            &lock,
            &entry,
            &ReprobedGroup {
                group,
                generated_mapping: &prepared.generated_mapping,
                generated_order: &evaluated.generated_order,
                repositories: &prepared.repositories,
                explicit_attributes: &evaluated.explicit_attributes,
                metadata: prepared.metadata.as_ref(),
            },
        );
        crate::observed_fs::replay_some(observations.as_ref());
        self.note_committed_roots(&obtained);
        crate::loading::commit_speculative_definitions(self, definitions);
        crate::ui::replay(output);
        Some(Ok(prepared))
    }

    /// The root of the registry module `repository`, not materialized yet,
    /// for a speculative extension preparation's loads: its tree published
    /// into the repository store now (as crate::module_root_warm warms it),
    /// never its demand slot; noted for the commit, which demands it.
    fn speculative_registry_root(&self, repository: &str) -> Result<&Path, String> {
        let unfetched = || {
            crate::repository_demand::note_sentinel_about(|| {
                format!("registry root @@{repository} (speculative)")
            });
            format!(
                "{}: repository @@{repository} is unfetched and this thread does not fetch",
                crate::repository_demand::NEEDS_REPOSITORY
            )
        };
        let Some(Ok(graph)) = self.state.resolved.get() else {
            return Err(unfetched());
        };
        let slots = self.state.speculative_registry_roots.get_or_init(|| {
            graph
                .modules
                .keys()
                .map(|name| (name.clone(), OnceLock::new()))
                .collect()
        });
        let Some(slot) = slots.get(repository) else {
            return Err(unfetched());
        };
        let root = slot
            // Never over the network: the command may never need it
            // (its preparation may not even be eligible).
            .get_or_init(|| self.warm_root_with(repository, true))
            .as_deref()
            .ok_or_else(unfetched)?;
        SPECULATIVE_ROOTS.with(|roots| {
            let mut roots = roots.borrow_mut();
            if !roots.iter().any(|(name, _)| name == repository) {
                roots.push((repository.to_owned(), root.to_path_buf()));
            }
        });
        Ok(root)
    }

    /// A loading worker's unit was blocked on `sentinel` (the no-demand
    /// sentinel): when it names a direct or extension-generated repository,
    /// execute that repository's rule ahead of its sequential demand.
    pub(crate) fn speculate(&self, sentinel: &str) {
        if let Some(canonical) = sentinel_repository(sentinel) {
            self.state.speculation.request(canonical);
        }
    }

    /// A load unit the sequential engine commits was blocked on `sentinel`
    /// (the no-demand sentinel): execute the direct or extension-generated
    /// repository it names ahead of its demand ([`Self::speculate`]), or
    /// warm the registry module root it names (crate::module_root_warm).
    pub(crate) fn fetch_blocked_ahead(&self, sentinel: &str) {
        if !crate::repository_demand::is_needs_repository(sentinel) {
            return;
        }
        self.speculate(sentinel);
        let Some(start) = sentinel.find(crate::repository_demand::NEEDS_REPOSITORY) else {
            return;
        };
        let repository = sentinel[start + crate::repository_demand::NEEDS_REPOSITORY.len()..]
            .strip_prefix(": repository @@")
            .and_then(|rest| rest.split_once(" is unfetched"))
            .map(|(name, _)| name);
        if let Some(repository) = repository
            && self.state.root_warmer.enabled()
        {
            self.state.root_warmer.request(
                self,
                ["BUILD.bazel", "BUILD"].map(|name| Label {
                    repository: repository.into(),
                    package: Default::default(),
                    name: name.into(),
                }),
            );
        }
    }

    /// Queue again the speculations blocked on a demand that is satisfied
    /// now ([`Self::sentinel_ready`]).
    pub(crate) fn retry_speculations(&self) {
        self.state
            .speculation
            .retry(&|blocked| self.sentinel_ready(blocked));
        self.retry_extension_speculations();
        self.retry_adopting_speculations();
    }

    /// One speculation of `canonical` on a fetch worker
    /// (crate::repository_speculation): the materialization the coordinator
    /// runs at its demand, in no-demand + reuse-only mode, recording the
    /// roots it obtains and capturing what it observes.
    fn speculation_job(&self, canonical: &str) -> crate::repository_speculation::Finished {
        use crate::repository_speculation::{Finished, Outcome};
        let _guard = crate::repository_demand::no_demand();
        let _reuse = crate::repository_demand::reuse_only();
        let _ = crate::repository_demand::take_order_dependent();
        // A repository an evaluator's pool load waits for may use the
        // finished speculative preparation of its extension group, as the
        // load does (crate::repository's `EvalAdoption`; the load's commit
        // prepares the group before the root counts). One blocked before on
        // a group's preparation while phase 1 runs on its pool may use that
        // group's (cold-p7): such an outcome is never published, the
        // coordinator's demand commits the groups first (`commit_adopting`).
        let adopting = self.adopting(canonical);
        let _adopting =
            AdoptingSpeculation(ADOPTING_SPECULATION.with(|flag| flag.replace(adopting)));
        let adoption = (self.eval_local_requested(canonical) || adopting).then(EvalAdoption::start);
        let slot = match self.speculation_slot(canonical) {
            // The coordinator evaluates it now (a local rule it executes
            // itself unless it takes this speculation: never both).
            Ok(slot) if adoption.is_some() && slot.evaluating() => {
                ahead_debug(|| {
                    format!("repository speculation {canonical}: the coordinator evaluates it")
                });
                return Finished::Failed;
            }
            Ok(slot) if slot.ready().is_none() => slot,
            Ok(_) => return Finished::Failed,
            Err(error) if crate::repository_demand::is_needs_repository(&error) => {
                ahead_debug(|| {
                    format!(
                        "repository speculation {canonical} (adopting {}) blocked before: {error}",
                        adoption.is_some()
                    )
                });
                self.note_blocked_on_group(canonical, &error, adoption.is_some());
                self.request_blocker_ahead(&error);
                return Finished::Blocked(error);
            }
            Err(_) => return Finished::Failed,
        };
        let ((result, obtained), held) = crate::download_warnings::collect(|| {
            UnitRoots::during(|| self.speculative_materialize(canonical))
        });
        // How to withdraw the tree it published in the store, computed
        // while its adoption is active (the spec key of the group
        // preparation it used): applied whenever its output is not
        // committed — not kept below, dropped at the demand or at the end
        // of phase 1 — so that the coordinator executes the rule (and
        // prints what it prints) instead of reusing the tree.
        let withdraw = result
            .as_ref()
            .ok()
            .and_then(|root| self.speculation_withdrawal(canonical, root));
        // Its transfers' warnings, unless its output is committed or it
        // published (crate::download_warnings).
        let mut held = ReleaseWarnings(Some(held));
        let eval_requested = adoption.is_some();
        // The groups it used speculatively other than its own (whose
        // speculative preparation holds its root slot): committed by the
        // coordinator's demand before the root counts.
        // Every group it used speculatively (its own included) is checked
        // by the coordinator's commit of an outcome it holds (the very
        // preparation, `commit_adopting`): a group prepared otherwise there
        // (a recorded input changed) drops the outcome.
        let adopted: Vec<String> = adoption.map(EvalAdoption::finish).unwrap_or_default();
        let own = self.ordinary_group_id(canonical);
        // Other groups it used: adopted here, or lifted from a published
        // root it obtained (`UnitRoots::note`: already among its obtained
        // keys). Either way their commit precedes its output.
        let mut foreign: Vec<String> = Vec::new();
        for key in adopted.iter().chain(
            obtained
                .keys
                .iter()
                .filter(|key| key.starts_with(EVAL_GROUP_KEY)),
        ) {
            if key.strip_prefix(EVAL_GROUP_KEY) != own && !foreign.contains(key) {
                foreign.push(key.clone());
            }
        }
        let order_dependent = crate::repository_demand::take_order_dependent();
        if eval_requested && order_dependent && result.is_err() {
            lock_ignoring_poison(&self.state.eval_local_refused).insert(canonical.to_owned());
        }
        let mut root = match result {
            Err(error) if crate::repository_demand::is_needs_repository(&error) => {
                ahead_debug(|| {
                    format!(
                        "repository speculation {canonical} (adopting {eval_requested}, order-dependent {order_dependent}) blocked: {error}"
                    )
                });
                if order_dependent {
                    return Finished::Failed;
                }
                self.note_blocked_on_group(canonical, &error, eval_requested);
                self.request_blocker_ahead(&error);
                self.request_label_attributes_ahead(canonical);
                return Finished::Blocked(error);
            }
            Err(error) => {
                ahead_debug(|| {
                    format!(
                        "repository speculation {canonical} (adopting {eval_requested}) failed: {error}"
                    )
                });
                return Finished::Failed;
            }
            Ok(root) => root,
        };
        let output = crate::repository_speculation::take_output();
        // Only an outcome that printed is ever withdrawn: the withdrawal
        // exists so that the next invocation prints what this execution
        // printed (its download warnings are part of its output). A silent
        // one — above all one that merely reused a publication that was
        // there before it — keeps its pointer: dropped unused at the end of
        // phase 1 because a reuse-only probe of another load published the
        // slot first (and recorded the pointer's read for the analysis
        // snapshot), withdrawing it deleted a pointer the build had used,
        // so the next invocation missed its snapshot on "READ
        // …/direct/specs/<spec>: No such file" (~/code canary cn-out18).
        let withdraw = withdraw.filter(|_| !output.is_empty());
        if !foreign.is_empty() {
            // Its output would precede the adopted groups' in the
            // sequential order (where its rule demanded them is not known),
            // but their commit writes theirs first: not kept.
            if !output.is_empty() {
                ahead_debug(|| {
                    format!(
                        "repository speculation {canonical} (adopting {foreign:?}) not kept: it printed"
                    )
                });
                // (Its warnings are released by `held`'s drop.)
                if let Some(withdraw) = withdraw {
                    withdraw();
                }
                return Finished::Failed;
            }
            // Published with the groups it used first among its obtained
            // keys: the root counts only once the coordinator committed
            // them, the very preparations (`count_root`) — unless one was
            // prepared otherwise already (held: dropped at the demand).
            // The keys it adopted itself go first (the lifted ones are
            // among its obtained keys already); taken off again if the
            // coordinator evaluates the slot meanwhile (it takes the
            // outcome, which lists them anew below).
            let spliced: Vec<String> = foreign
                .iter()
                .filter(|key| !obtained.keys.contains(key))
                .cloned()
                .collect();
            // The groups' check and the publication under the flight lock:
            // a group the coordinator prepared otherwise before is seen
            // (its slot, or `dropped`), one it prepares at this very moment
            // only after — that root's count then fails closed.
            let flight = lock_ignoring_poison(&self.state.eval_group_flight);
            let (kept, obtained) = if self.groups_still_speculated(&flight, &foreign) {
                let mut obtained = obtained;
                obtained.keys.splice(0..0, spliced.iter().cloned());
                match slot.publish_speculated(root, obtained) {
                    Ok(()) => {
                        drop(flight);
                        ahead_debug(|| {
                            format!(
                                "repository speculation {canonical} published (adopting {foreign:?})"
                            )
                        });
                        held.0.take();
                        self.retry_adopting_speculations();
                        return Finished::Published;
                    }
                    Err((kept, mut obtained)) => {
                        obtained.keys.drain(0..spliced.len());
                        (kept, obtained)
                    }
                }
            } else {
                (root, obtained)
            };
            drop(flight);
            root = kept;
            ahead_debug(|| {
                format!("repository speculation {canonical} kept (adopting {foreign:?})")
            });
            let mut obtained = obtained;
            obtained.keys.splice(0..0, adopted);
            return Finished::Done(Box::new(Outcome {
                root,
                output,
                obtained,
                withdraw,
                warnings: held.0.take(),
            }));
        }
        let (root, obtained) = if output.is_empty() {
            // `BAZEL_RS_DEBUG_SPECULATION_PROBE_FIRST=<canonical>`: a
            // reuse-only probe of another load publishes the slot just
            // before this speculation does (the window between the probe's
            // last check that no speculation runs and its publication):
            // the probe's value counts, this outcome is never taken.
            if std::env::var_os("BAZEL_RS_DEBUG_SPECULATION_PROBE_FIRST")
                .is_some_and(|name| name == canonical)
            {
                eprintln!("bazel-rs: debug: a probe published @@{canonical} first");
                let _ = slot.publish_speculated(
                    root.clone(),
                    crate::repository_demand::Obtained {
                        keys: obtained.keys.clone(),
                        observations: obtained.observations.clone(),
                    },
                );
            }
            match slot.publish_speculated(root, obtained) {
                Ok(()) => {
                    ahead_debug(|| {
                        format!(
                            "repository speculation {canonical} (adopting {eval_requested}) published"
                        )
                    });
                    held.0.take();
                    // Into a group's speculative preparation, perhaps:
                    // speculations blocked on it may go on.
                    self.retry_adopting_speculations();
                    return Finished::Published;
                }
                // The coordinator evaluates the slot: it takes the outcome
                // (or a probe published the slot first: never taken, and
                // nothing withdrawn, as it printed nothing).
                Err(kept) => kept,
            }
        } else {
            (root, obtained)
        };
        let mut obtained = obtained;
        obtained.keys.splice(0..0, adopted);
        // Its output, warnings included, is the coordinator's to write; the
        // warnings are released if it never is.
        Finished::Done(Box::new(Outcome {
            root,
            output,
            obtained,
            withdraw,
            warnings: held.0.take(),
        }))
    }

    /// A speculation (of a repository the build demands) is blocked on
    /// `sentinel`: what it waits for is demanded too, so it is prepared
    /// ahead as well (cold-eval P4a/P4b) — an extension group's
    /// speculative preparation, a repository executed with the speculative
    /// preparation of its group, or a repository's speculation. Scheduling
    /// only (a registry module root is warmed; the lane or the sequential
    /// pass materializes it).
    fn request_blocker_ahead(&self, sentinel: &str) {
        if !self.ahead() {
            return;
        }
        if let Some(id) = self.speculated_group_blocker(sentinel) {
            self.request_eval_group(id);
        } else if let Some(canonical) = self.eval_local_blocker(sentinel) {
            self.request_eval_local(canonical);
        } else {
            // A repository's speculation, or a registry module root warmed.
            self.fetch_blocked_ahead(sentinel);
        }
    }

    /// The repositories the label attributes of the repository rule of
    /// `canonical` name, prepared ahead ([`Self::request_blocker_ahead`];
    /// registry module roots warmed): a speculation blocked on one of them
    /// would otherwise find the next one only on its next attempt (Bazel
    /// resolves every label attribute when a fetch starts,
    /// StarlarkRepositoryContext.enforceLabelAttributes).
    fn request_label_attributes_ahead(&self, canonical: &str) {
        if !self.ahead() {
            return;
        }
        let Ok(runtime) = self.direct_runtime() else {
            return;
        };
        let attributes = match runtime.catalog.repositories.get(canonical) {
            Some(entry) => runtime
                .groups
                .get(&entry.group_id)
                .and_then(DemandSlot::ready)
                .and_then(|prepared| prepared.attributes.get(entry.declaration_index)),
            None => {
                let Some((prefix, name)) = canonical.rsplit_once('+') else {
                    return;
                };
                let Some(id) = runtime.catalog.ordinary_routes.get(prefix) else {
                    return;
                };
                runtime
                    .ordinary
                    .get(id)
                    .and_then(DemandSlot::ready)
                    .or_else(|| self.speculated_group(id))
                    .and_then(|prepared| prepared.repositories.get(name))
                    .map(|repository| &repository.attributes)
            }
        };
        let Some(attributes) = attributes else {
            return;
        };
        let mut repositories = BTreeSet::new();
        let mut note = |text: &str| {
            if let Ok(label) = Label::parse_canonical(text)
                && !label.repository.is_empty()
                && label.repository != canonical
            {
                repositories.insert(label.repository);
            }
        };
        for value in attributes.values() {
            match value {
                AttrValue::Label(Some(text)) => note(text),
                AttrValue::Labels(texts) => texts.iter().for_each(|text| note(text)),
                AttrValue::LabelKeyedStringDict(entries) => {
                    entries.iter().for_each(|(text, _)| note(text))
                }
                AttrValue::StringKeyedLabelDict(entries) => {
                    entries.iter().for_each(|(_, text)| note(text))
                }
                AttrValue::LabelListDict(entries) => entries
                    .iter()
                    .flat_map(|(_, texts)| texts)
                    .for_each(|text| note(text)),
                _ => {}
            }
        }
        let modules = self
            .state
            .resolved
            .get()
            .and_then(|graph| graph.as_ref().ok());
        for repository in repositories {
            if modules.is_some_and(|graph| graph.modules.contains_key(repository.as_str())) {
                if self.state.root_warmer.enabled() {
                    self.state.root_warmer.request(
                        self,
                        ["BUILD.bazel", "BUILD"].map(|name| Label {
                            repository: repository.clone(),
                            package: Default::default(),
                            name: name.into(),
                        }),
                    );
                }
                continue;
            }
            self.request_blocker_ahead(&format!(
                "{}: runtime {}:repository:{repository} is unfetched",
                crate::repository_demand::NEEDS_REPOSITORY,
                self.state.runtime_id
            ));
        }
    }

    /// How to withdraw the publication at `root` a speculation of
    /// `canonical` made (crate::repository_speculation::withdraw_pointer), when
    /// the coordinator never commits it.
    fn speculation_withdrawal(
        &self,
        canonical: &str,
        root: &Path,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let identity = root.file_name()?.to_str()?.to_owned();
        let cache = self.source_cache_path().ok()?.to_path_buf();
        // Memoized already; what computing them observes counts nowhere.
        let (spec_key, workspace) = crate::observed_fs::discard(|| {
            let runtime = self.direct_runtime().ok()?;
            let spec_key = if let Some(entry) = runtime.catalog.repositories.get(canonical) {
                let prepared = runtime.groups.get(&entry.group_id)?.ready()?;
                let group = &runtime.catalog.groups[&entry.group_id];
                let attributes = &prepared.attributes[entry.declaration_index];
                self.direct_spec_key(prepared, group, attributes).ok()?
            } else {
                match self.ordinary_repository(canonical) {
                    Ok((prepared, repository)) => prepared.spec_key(self, repository).ok()?,
                    // Its group only prepared speculatively, outside an
                    // adoption: that preparation's key (cold-p7).
                    Err(_) => {
                        let (prefix, name) = canonical.rsplit_once('+')?;
                        let id = runtime.catalog.ordinary_routes.get(prefix)?;
                        let prepared = self.speculated_group(id)?;
                        prepared
                            .spec_key(self, prepared.repositories.get(name)?)
                            .ok()?
                    }
                }
            };
            let workspace = crate::observed_fs::canonicalize(self.main_root()).ok()?;
            Some((spec_key, crate::repository_warm::workspace_text(&workspace)))
        })?;
        let canonical = canonical.to_owned();
        Some(Box::new(move || {
            crate::repository_speculation::withdraw_pointer(
                &cache,
                &canonical,
                &spec_key,
                Some(&workspace),
                &identity,
            );
        }))
    }

    /// The root slot of a direct or extension-generated repository that may
    /// be speculated: a direct repository, or a repository of an extension
    /// group the coordinator prepared (an unprepared group blocks the
    /// speculation instead, [`Self::speculative_materialize`]).
    fn speculation_slot(&self, canonical: &str) -> Result<&DemandSlot<PathBuf>, String> {
        let runtime = self.direct_runtime()?;
        if let Some(slot) = runtime.roots.get(canonical) {
            return Ok(slot);
        }
        let (_, repository) = self.ordinary_repository(canonical)?;
        Ok(&repository.root)
    }

    /// [`Self::speculation_job`]'s materialization: exactly the
    /// coordinator's, for non-local rules only.
    fn speculative_materialize(&self, canonical: &str) -> Result<PathBuf, String> {
        let runtime = self.direct_runtime()?;
        if let Some(entry) = runtime.catalog.repositories.get(canonical) {
            let prepared = self.prepare_direct_group(&entry.group_id)?;
            let _local = if prepared.definition.local {
                Some(self.eval_local_scope(canonical)?)
            } else {
                None
            };
            return self.materialize_direct(canonical, entry, prepared);
        }
        let (prepared, repository) = self.ordinary_repository(canonical)?;
        let _local = if repository.definition.local {
            Some(self.eval_local_scope(canonical)?)
        } else {
            None
        };
        self.materialize_ordinary(prepared, repository)
    }

    /// Whether local executions are (or may be) captured for replay: this
    /// set's capture, or the process-wide one installed after the set was
    /// made (crate::snapshot::replay::install: no local rule runs ahead
    /// then).
    fn replay_capturing(&self) -> bool {
        self.state.replay.is_some() || crate::snapshot::replay::global().is_some()
    }

    /// Whether the pool's lane asked repository speculation for the local
    /// rule `canonical` ([`Self::wait_eval_local`]): the coordinator's own
    /// evaluation of its root then takes the speculation (waiting while it
    /// runs) instead of executing the rule a second time.
    fn eval_local_requested(&self, canonical: &str) -> bool {
        lock_ignoring_poison(&self.state.eval_local).contains(canonical)
            || lock_ignoring_poison(&self.state.eval_local_ahead).contains(canonical)
    }

    /// A local rule's speculative execution, only for an evaluator's pool
    /// load waiting for it ([`Self::eval_local_blocker`]) and never while
    /// local executions are captured for replay (crate::snapshot::replay):
    /// [`EVAL_LOCAL`] while the guard lives.
    fn eval_local_scope(&self, canonical: &str) -> Result<EvalLocalGuard, String> {
        if self.replay_capturing() || !self.eval_local_requested(canonical) {
            return Err("a local repository rule is never speculated".to_owned());
        }
        Ok(EvalLocalGuard(EVAL_LOCAL.with(|local| local.replace(true))))
    }

    /// The coordinator demands a repository whose speculation's outcome it
    /// took: committed ([`Self::commit_speculation`]) — or `None`, the
    /// outcome dropped and the rule executed by the coordinator, when it
    /// used the speculative preparation of another extension group
    /// (cold-p7, [`Self::note_blocked_on_group`]) that is not the one this
    /// demand prepares. The rule's execution demands such a group where
    /// it reads one of its repositories, so it is prepared here (the
    /// speculation's commit, with its lockfile checks, or the
    /// coordinator's own preparation) before the outcome counts. An
    /// outcome that adopted another group holds no output of its own (an
    /// adopting speculation that printed is not kept), so nothing it wrote
    /// precedes that group's output; an outcome that used only its own
    /// group's speculative preparation may hold output, which that group's
    /// commit precedes as in the walk.
    fn commit_adopting(&self, outcome: crate::repository_speculation::Outcome) -> Option<PathBuf> {
        let groups: Vec<&str> = outcome
            .obtained
            .keys
            .iter()
            .filter_map(|key| key.strip_prefix(EVAL_GROUP_KEY))
            .collect();
        for id in groups {
            let prepared = self.evaluate_ordinary_group(id).ok();
            let same = prepared.is_some_and(|prepared| {
                self.speculated_group(id)
                    .is_some_and(|used| std::ptr::eq(prepared, &**used))
            });
            ahead_debug(|| {
                format!(
                    "commit of a repository speculation adopting {id}: the same preparation {same}"
                )
            });
            if !same {
                outcome.discard();
                return None;
            }
        }
        Some(self.commit_speculation(outcome))
    }

    /// The coordinator demands a repository a speculation executed: what
    /// the execution observed reaches the analysis snapshot's recording,
    /// the roots it obtained count, and what it printed is written — where
    /// the sequential engine executes the rule.
    fn commit_speculation(&self, outcome: crate::repository_speculation::Outcome) -> PathBuf {
        crate::observed_fs::replay_some(outcome.obtained.observations.as_ref());
        self.note_committed_roots(&outcome.obtained.keys);
        // Its notes are marked (crate::ui).
        let _shared = crate::ui::SharedWork::enter();
        crate::ui::emit(&outcome.output);
        outcome.root
    }

    /// The repository of a host path for RepoCacheFriendlyPath
    /// (RepoRecordedInput.java:325-405, formed by toRepoCacheFriendlyPath,
    /// StarlarkBaseExternalContext.java:1656-1704): the repository whose
    /// materialized root is the longest one containing `path` (the main
    /// repository is `""`) and `path` relative to that root. Bazel's
    /// external repositories all live under `<output_base>/external`,
    /// outside the workspace; native roots are the repository store under
    /// the cache directory — by default inside the workspace — and
    /// local_path_override directories, so the most specific root names
    /// the repository. Roots match as materialized or canonicalized
    /// (memoized like `link_policy`); equally long roots (repositories
    /// sharing one content-addressed tree) resolve to the smallest name.
    ///
    /// A path in the repository store ([`Self::in_repository_store`]) is
    /// never keyed to the main repository (review i20): one that no
    /// materialized root contains (a store directory, a tree no repository
    /// of this invocation names) is None — spelled absolute — with the
    /// cache inside the workspace exactly as with the cache outside it, and
    /// never an `@@//<cache>/...` key, which the lockfile check treats as
    /// outdated (`LockInputProbe`).
    pub(crate) fn friendly_repository(&self, path: &Path) -> Option<(String, PathBuf)> {
        // A path in a repository's directory (its slot, genuine's
        // `<output_base>/external/<name>/rel`, toRepoCacheFriendlyPath
        // :1656-1704) is `@@<name>//rel`, whatever the slot links now.
        if let Some(found) = self.in_repository_directory(path) {
            return Some(found);
        }
        // The sequential engine's roots (W6 review F2): a root a phase-1
        // prefetch worker happened to probe first must not change a key.
        let roots = self.sequential_roots();
        if crate::repository_speculation::active() || EVALUATING_AHEAD.with(std::cell::Cell::get) {
            return self.speculative_friendly_repository(roots, path);
        }
        self.friendly_in(roots, path)
    }

    /// [`Self::friendly_repository`] on a speculation's thread
    /// (crate::repository_speculation): the sequential engine forms the key
    /// where it executes the rule, with the roots that count then — those
    /// that count now, those the rule obtains itself (and, transitively, the
    /// roots their publishing probes obtained), and possibly roots that only
    /// begin to count later. A root that begins to count later could change
    /// the key only of a path in the repository store (every other root
    /// counts from the start), and only if it is materialized by then. So
    /// the key is the one formed with the roots that count now plus the
    /// rule's own, and when every materialized root would form another key,
    /// or the path is in the store but in no such root, the speculation
    /// notes an order-dependent decision and never publishes
    /// (`speculation_order_check`). Residual: two repositories publishing
    /// the very same tree, the one with the smaller name materialized later.
    fn speculative_friendly_repository(
        &self,
        mut roots: Vec<(String, PathBuf)>,
        path: &Path,
    ) -> Option<(String, PathBuf)> {
        let mut adopted = Vec::new();
        if let Some(Ok(runtime)) = self.state.direct.get() {
            let mut pending: Vec<String> = UNIT_ROOTS
                .with(|obtained| obtained.borrow().clone())
                .unwrap_or_default()
                .into_iter()
                .collect();
            let mut seen = BTreeSet::new();
            while let Some(name) = pending.pop() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                if let Some(slot) = runtime.root_slot(&name)
                    && let Some(root) = slot.ready()
                {
                    roots.push((name, root.clone()));
                    pending.extend(slot.obtained().iter().cloned());
                } else if let Some(slot) = self.adopted_root_slot(runtime, &name)
                    && let Some(root) = slot.ready()
                {
                    // A repository of a group this thread uses
                    // speculatively (cold-p7): its commit commits the group
                    // first, so the root counts where this outcome does.
                    adopted.push((name, root.clone()));
                    pending.extend(slot.obtained().iter().cloned());
                }
            }
        }
        // An evaluation ahead (cold-eval P4b): the registry module roots it
        // read from warm trees count too — its commit demands them first,
        // in first-use order, and keeps it only when they are those trees.
        let mut materialized_roots = self.materialized_roots();
        roots.extend(adopted.iter().cloned());
        materialized_roots.extend(adopted);
        if EVALUATING_AHEAD.with(std::cell::Cell::get) {
            let used = SPECULATIVE_ROOTS.with(|used| used.borrow().clone());
            roots.extend(used.iter().cloned());
            materialized_roots.extend(used);
        }
        let speculative = self.friendly_in(roots, path);
        let materialized = self.friendly_in(materialized_roots, path);
        if speculative != materialized || (speculative.is_none() && self.in_repository_store(path))
        {
            crate::repository_demand::note_order_dependent();
        }
        speculative
    }

    /// The root slot of `canonical` in the speculative preparation of its
    /// extension group when the work on this thread uses that preparation
    /// (adopted by an evaluator's pool load or a repository speculation,
    /// [`EvalAdoption`]; by an extension's speculative preparation,
    /// [`Self::adopt_speculated_group`]) and the coordinator has not
    /// prepared the group: the commit of that work commits the group first.
    fn adopted_root_slot<'r>(
        &'r self,
        runtime: &'r DirectRuntime,
        canonical: &str,
    ) -> Option<&'r DemandSlot<PathBuf>> {
        let (prefix, generated) = canonical.rsplit_once('+')?;
        let id = runtime.catalog.ordinary_routes.get(prefix)?;
        if runtime
            .ordinary
            .get(id)
            .and_then(DemandSlot::ready)
            .is_some()
        {
            return None;
        }
        let used = EVAL_GROUPS.with(|groups| {
            groups
                .borrow()
                .as_ref()
                .is_some_and(|groups| groups.iter().any(|group| group == id))
        }) || ADOPTED
            .with(|adopted| adopted.borrow().0.iter().any(|(group, _)| group == id));
        if !used {
            return None;
        }
        self.speculated_group(id)?
            .repositories
            .get(generated)
            .map(|repository| &repository.root)
    }

    /// [`Self::friendly_repository`] over `roots`.
    fn friendly_in(&self, roots: Vec<(String, PathBuf)>, path: &Path) -> Option<(String, PathBuf)> {
        let mut canonical = self
            .link_canonical_all(roots.iter().map(|(_, root)| root.as_path()))
            .into_iter();
        // longest_root asks once per root, in order.
        let found = longest_root(roots, |_| canonical.next().flatten(), path);
        found.filter(|(name, _)| !(name.is_empty() && self.in_repository_store(path)))
    }

    /// The repository whose directory (`<store>/external/<name>`,
    /// crate::repository_slots) contains `path`, and `path` relative to it —
    /// spelled through the store path, its canonical form or, for a
    /// workspace-relative store, the workspace root as given (like
    /// [`Self::in_repository_store`]). Lexical: the path itself is not
    /// resolved. A `#long-` directory names no repository (its name is a
    /// digest).
    fn in_repository_directory(&self, path: &Path) -> Option<(String, PathBuf)> {
        let store = self.source_cache_path().ok()?;
        let given = self
            .state
            .source_cache
            .is_relative()
            .then(|| self.state.root.join(&self.state.source_cache));
        let canonical = {
            let mut memo = self
                .state
                .link_canonical
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match memo.get(store.as_os_str()) {
                Some(canonical) => Some(canonical.clone()),
                None => crate::observed_fs::canonicalize(store)
                    .ok()
                    .inspect(|canonical| {
                        memo.insert(store.as_os_str().to_owned(), canonical.clone());
                    }),
            }
        };
        let rest = [Some(store.to_path_buf()), canonical, given]
            .into_iter()
            .flatten()
            .find_map(|store| {
                path.strip_prefix(store.join(crate::repository_slots::SLOTS))
                    .ok()
                    .map(Path::to_path_buf)
            })?;
        let mut components = rest.components();
        let std::path::Component::Normal(name) = components.next()? else {
            return None;
        };
        let name = name.to_str()?;
        (!name.starts_with('#') && !name.starts_with('.'))
            .then(|| (name.to_owned(), components.as_path().to_path_buf()))
    }

    /// Whether `path` lies in the native repository store
    /// ([`Self::source_cache_path`]: content-addressed trees, their
    /// manifests and stages, module extension working directories) —
    /// spelled through the store path, its canonical form or, for a
    /// workspace-relative store, the workspace root as given. Lexical: the
    /// path itself is not resolved.
    pub(crate) fn in_repository_store(&self, path: &Path) -> bool {
        let Ok(store) = self.source_cache_path() else {
            return false;
        };
        if path.starts_with(store)
            || (self.state.source_cache.is_relative()
                && path.starts_with(self.state.root.join(&self.state.source_cache)))
        {
            return true;
        }
        let canonical = {
            let mut memo = self
                .state
                .link_canonical
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match memo.get(store.as_os_str()) {
                Some(canonical) => Some(canonical.clone()),
                None => link_canonical_form(store).ok().inspect(|canonical| {
                    memo.insert(store.as_os_str().to_owned(), canonical.clone());
                }),
            }
        };
        canonical.is_some_and(|canonical| path.starts_with(canonical))
    }

    /// Host prefixes no shorter materialized root may claim for links: the
    /// repository store (stale trees, private stages and trash) and, with the
    /// CLI layout `--cache-dir/repositories`, the whole `--cache-dir` root
    /// (action outputs and downloads too).
    pub fn link_blocked_prefixes(&self) -> Vec<PathBuf> {
        let Ok(store) = self.source_cache_path() else {
            return Vec::new();
        };
        let mut blocked = vec![store.to_path_buf()];
        if store.file_name().is_some_and(|name| name == "repositories")
            && let Some(root) = store.parent()
        {
            blocked.push(root.to_path_buf());
        }
        blocked
    }

    /// Record, once, the canonical forms the link policy and the
    /// recorded-input keys use (W6R): of every root that counts for the
    /// sequential engine now ([`Self::sequential_roots`]), of the
    /// repository store and of the blocked prefixes. [`Self::link_policy`],
    /// [`Self::friendly_repository`], [`Self::in_repository_store`] and
    /// crate::source_links take them unrecorded: which roots they see
    /// when depends on the loading thread count (a worker's unit asks while
    /// it runs), while every root that counted at some point of planning
    /// still counts at its end — call this at the end of planning, inside
    /// the recording window. The same set at every thread count.
    pub fn record_link_anchors(&self) {
        if !crate::observed_fs::recording()
            || !crate::observed_fs::hook(crate::observed_fs::Hook::Canon)
        {
            return;
        }
        let mut paths: Vec<PathBuf> = self
            .sequential_roots()
            .into_iter()
            .map(|(_, root)| root)
            .collect();
        if let Ok(store) = self.source_cache_path() {
            paths.push(store.to_path_buf());
        }
        paths.extend(self.link_blocked_prefixes());
        // A test hook (tests/snapshot_prefetch.rs): a background worker
        // that created the store just before these records — the recording
        // must be the one of a run whose workers never did
        // (crate::observed_fs::create_with_window).
        // snapshot-unrecorded: a debug hook (runs with one are never saved).
        if std::env::var_os("BAZEL_RS_DEBUG_STORE_RACE").is_some_and(|value| value == "create")
            && let Ok(store) = self.source_cache_path()
        {
            // snapshot-unrecorded: the hook's write, never an observation.
            let _ = std::fs::create_dir_all(store);
        }
        for path in paths {
            let _ = crate::observed_fs::canonicalize(&path);
        }
    }

    /// Whether `repository` is a repository generated by a repository rule
    /// (a `use_repo_rule` declaration or a module extension's repository
    /// call), executed through `repository_ctx`. Never resolves, fetches or
    /// executes anything.
    pub fn is_repository_rule_generated(&self, repository: &str) -> bool {
        if repository.is_empty() {
            return false;
        }
        if let Some(pinned) = self.pinned_tables() {
            return pinned
                .roots
                .get(repository)
                .is_some_and(|root| root.generated);
        }
        let Some(Ok(runtime)) = self.state.direct.get() else {
            return false;
        };
        if runtime.catalog.repositories.contains_key(repository) {
            return true;
        }
        runtime.ordinary.values().any(|slot| {
            slot.ready().is_some_and(|prepared| {
                prepared
                    .repositories
                    .values()
                    .any(|generated| generated.canonical_name == repository)
            })
        })
    }

    /// The memoized [`link_canonical_form`] of each of `paths`, in order.
    /// Only existing paths are memoized: a prefix created later in the
    /// invocation is canonicalized again. The memo is locked once to look
    /// the paths up and once to insert what was missing, never while the
    /// filesystem is asked (the coordinator and the loading workers ask
    /// for link policies all the time; two threads canonicalizing the same
    /// new root get the same answer).
    fn link_canonical_all<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Vec<Option<PathBuf>> {
        let memo = || {
            self.state
                .link_canonical
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut missing = Vec::new();
        let mut canonical: Vec<Option<PathBuf>> = {
            let memo = memo();
            paths
                .into_iter()
                .enumerate()
                .map(|(index, path)| {
                    let known = memo.get(path.as_os_str()).cloned();
                    if known.is_none() {
                        missing.push((index, path));
                    }
                    known
                })
                .collect()
        };
        if missing.is_empty() {
            return canonical;
        }
        let found: Vec<(usize, &Path, PathBuf)> = missing
            .into_iter()
            .filter_map(|(index, path)| {
                link_canonical_form(path)
                    .ok()
                    .map(|canonical| (index, path, canonical))
            })
            .collect();
        let mut memo = memo();
        for (index, path, path_canonical) in found {
            memo.insert(path.as_os_str().to_owned(), path_canonical.clone());
            canonical[index] = Some(path_canonical);
        }
        canonical
    }

    /// The canonical materialized roots of [`Self::link_policy`] (`slot`:
    /// those counting for the sequential engine or all), kept up to date
    /// incrementally: a root that began to count since is canonicalized
    /// and added as the shared list's next chunk; the earlier roots are
    /// neither listed nor looked up again (thousands of roots, a policy per
    /// package load). A root whose canonical form fails (it does not exist
    /// yet) is retried at the next call. Roots only begin to count and
    /// never change their path, so a list made of every root some visit
    /// saw is the list of the latest such visit: a snapshot of the roots
    /// as they were then.
    fn link_others(&self, slot: usize, sequential: bool) -> Arc<crate::source_links::RootList> {
        let lock = || {
            self.state
                .link_others
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let count = self.roots_materialized_count(sequential);
        // The roots to canonicalize (outside the lock): the ones not known
        // when this call counted more roots than the last visit, and those
        // that failed before.
        let (visited, mut pending) = {
            let mut cache = lock();
            let known = &mut cache[slot];
            if known.visited == count && known.failed.is_empty() {
                return Arc::clone(&known.others);
            }
            let mut pending = known.failed.clone();
            let mut visited = known.visited;
            if known.visited != count {
                visited = 0;
                self.visit_roots_materialized(sequential, |name, root| {
                    visited += 1;
                    if !known.holds(name, root)
                        && !known
                            .failed
                            .iter()
                            .any(|(failed, path)| failed == name && path == root)
                    {
                        pending.push((name.to_owned(), root.to_path_buf()));
                    }
                });
            }
            (visited, pending)
        };
        let canonical = self.link_canonical_all(pending.iter().map(|(_, path)| path.as_path()));
        let mut cache = lock();
        let known = &mut cache[slot];
        let mut added = Vec::new();
        let mut failed = Vec::new();
        for ((name, root), canonical) in pending.drain(..).zip(canonical) {
            if known.holds(&name, &root) {
                continue;
            }
            match canonical {
                Some(canonical) => {
                    known.names.entry(name.clone()).or_default().push(root);
                    added.push((name, canonical));
                }
                None => failed.push((name, root)),
            }
        }
        if !added.is_empty() {
            let mut others = (*known.others).clone();
            others.extend(added);
            known.others = Arc::new(others);
        }
        // What a later visit found fails again only if it is still missing.
        known.failed.retain(|(name, root)| {
            !known
                .names
                .get(name)
                .is_some_and(|roots| roots.contains(root))
        });
        for root in failed {
            if !known.failed.contains(&root) {
                known.failed.push(root);
            }
        }
        known.visited = known.visited.max(visited);
        Arc::clone(&known.others)
    }

    /// The materialized roots a [`Self::link_policy`] made now holds (its
    /// `others`), without the rest of the policy: the very `Arc` until a
    /// root is added to the list, so a resolution made under a policy whose
    /// list is still this one would be made the same now (the engines'
    /// symlinked-source memos, `Engine::source_target`). `None` in the
    /// publication-proof mode, whose policies hold no roots.
    pub(crate) fn link_roots(&self) -> Option<Arc<crate::source_links::RootList>> {
        (!self.state.publication_proof).then(|| self.link_roots_held())
    }

    /// [`Self::link_roots`] outside the publication-proof mode.
    fn link_roots_held(&self) -> Arc<crate::source_links::RootList> {
        let sequential = crate::observed_fs::recording()
            && crate::observed_fs::hook(crate::observed_fs::Hook::Link);
        // The same roots as last time share the canonical list (a root
        // that does not exist yet is retried: such a list is not kept).
        // Neither lock is held while a path is canonicalized: the
        // coordinator and the loading workers ask for policies all the
        // time, and two threads canonicalizing the same new root get the
        // same answer. Roots only begin to count: as many as last time are
        // the same ones ([`Self::roots_materialized_count`]), recognized
        // without building the list (a `.bzl` load through a link asks for
        // a policy each time, while thousands of roots count).
        let slot = usize::from(sequential);
        self.link_others(slot, sequential)
    }

    /// The shared native link policy for reads of `repository`'s sources,
    /// `.bzl` files and globs (`source_links::LinkPolicy`): materialized roots
    /// and blocked store prefixes, plus host-path reads for repositories
    /// generated by repository rules.
    ///
    /// While the analysis snapshot records (W6R), the roots are those that
    /// count for the sequential engine ([`Self::sequential_roots`]): a root
    /// a worker's probe published but the sequential engine has not
    /// obtained yet is a published store tree, which anchors a link in any
    /// order anyway (crate::source_links::StoreTrees), so no link decision
    /// changes, but what the policy records does not depend on the
    /// workers' progress — a crossing's REPO record is the threads-1 one.
    /// The canonical forms of the roots, the store and the blocked
    /// prefixes are taken unrecorded (which roots a policy holds depends
    /// on when a worker's unit asks); [`Self::record_link_anchors`]
    /// records them once.
    pub fn link_policy(&self, repository: &str) -> crate::source_links::LinkPolicy {
        if self.state.publication_proof {
            // Retained store files reached through a symlink cannot prove
            // their producer's current intent, even if their bytes verify.
            return crate::source_links::LinkPolicy {
                blocked: self
                    .link_blocked_prefixes()
                    .into_iter()
                    .map(|path| crate::observed_fs::canonicalize(&path).unwrap_or(path))
                    .collect(),
                ..Default::default()
            };
        }
        let others = self.link_roots_held();
        let prefixes = self.link_blocked_prefixes();
        let store = self.source_cache_path().ok();
        let mut canonical =
            self.link_canonical_all(prefixes.iter().map(PathBuf::as_path).chain(store));
        let store_canonical = store.and_then(|_| canonical.pop().flatten());
        let blocked = prefixes
            .into_iter()
            .zip(canonical)
            .map(|(path, canonical)| canonical.unwrap_or(path))
            .collect();
        // Published store trees anchor links whatever was materialized
        // before (PLAN-L2 update 1 §(c)).
        let store = store_canonical.map(|store| {
            crate::source_links::StoreTrees::new(store, self.state.verified_trees.clone())
        });
        crate::source_links::LinkPolicy {
            others,
            blocked,
            host_reads: self.is_repository_rule_generated(repository),
            store,
        }
    }

    pub fn root(&self, repository: &str) -> Result<&Path, String> {
        validate_repository_name(repository)?;
        if repository.is_empty() {
            return Ok(&self.state.root);
        }
        if let Some(pinned) = self.pinned_tables() {
            return pinned
                .roots
                .get(repository)
                .map(|root| root.path.as_path())
                .ok_or_else(|| format!("repository @@{repository} is {NOT_PINNED}"));
        }
        let root = {
            // Repository work (a rule's execution, an extension's
            // evaluation) is the repository set's, not one engine's.
            let _shared = crate::ui::SharedWork::enter();
            self.external_root(repository)?
        };
        if self.state.replay.is_some() {
            crate::snapshot::replay::note_lookup(|| {
                crate::snapshot::replay::Lookup::Root(repository.to_owned())
            });
        }
        if let Some(capture) = self.capturing() {
            capture.note_root(repository, root, || {
                self.is_repository_rule_generated(repository)
            });
        }
        Ok(root)
    }

    /// [`Self::root`] of a non-main repository of an unpinned set.
    fn external_root(&self, repository: &str) -> Result<&Path, String> {
        let graph = self.resolve_graph()?;
        if repository == "bazel_tools"
            && self.state.options.builtin_profile == module_graph::BuiltinProfile::ExplicitModules
            && !graph.modules.contains_key(repository)
        {
            // Every module's mapping names @@bazel_tools (module_graph::mapping),
            // but this profile has no built-in contents to materialize.
            return Err(BAZEL_TOOLS_UNAVAILABLE.to_owned());
        }
        let Some(module) = graph.modules.get(repository) else {
            if self.state.publication_proof {
                return self.proof_generated_root(repository);
            }
            return if self
                .direct_runtime()?
                .catalog
                .repositories
                .contains_key(repository)
            {
                self.direct_root(repository)
            } else {
                self.ordinary_root(repository)
            };
        };
        // MODULE overrides affect discovery metadata, not the upstream special
        // repository filesystem precedence for the canonical built-in name.
        if repository == "bazel_tools"
            && self.state.options.builtin_profile == module_graph::BuiltinProfile::Bazel93Builtins
        {
            let roots = self.state.registry_roots.get_or_init(|| {
                graph
                    .modules
                    .keys()
                    .map(|name| (name.clone(), OnceLock::new()))
                    .collect()
            });
            let unmaterialized = roots[repository].get().is_none();
            let root = guarded_root_slot(&roots[repository], repository, || {
                let cache = self.source_cache_path()?.join("builtins");
                let _span = crate::timeline::span("builtin", || "bazel_tools".to_owned());
                if self.state.publication_proof {
                    crate::builtin_tools::probe_existing(&cache)
                } else {
                    crate::builtin_tools::materialize(&cache)
                }
            });
            if unmaterialized && root.is_ok() {
                self.retry_extension_speculations();
            }
            return root;
        }
        match &module.source {
            ModuleSource::Embedded(_) => Err("embedded module source requires the genuine built-in profile and canonical bazel_tools repository".to_owned()),
            ModuleSource::LocalPath(root) => Ok(root),
            ModuleSource::Git {
                spec,
                local_patches,
                tree,
            } => {
                if self.state.publication_proof {
                    // Discovery already proved this exact current Git key and
                    // recorded its integrity before evaluating its MODULE.
                    return Ok(&tree.root);
                }
                let roots = self.state.registry_roots.get_or_init(|| {
                    graph
                        .modules
                        .keys()
                        .map(|name| (name.clone(), OnceLock::new()))
                        .collect()
                });
                guarded_root_slot(&roots[repository], repository, || {
                    spec.validate(self.state.options.allow_remote)?;
                    if !tree.commit.eq_ignore_ascii_case(&spec.commit) {
                        return Err(format!("Git commit mismatch for repository @@{repository}"));
                    }
                    let (verified, ()) = crate::git_source::materialize(
                        spec,
                        local_patches,
                        self.source_cache_path()?,
                        self.state.options.allow_remote,
                        |_, bytes| {
                            if bytes != tree.module_file {
                                return Err(format!("Git MODULE differs from resolved graph for repository @@{repository}"));
                            }
                            Ok(())
                        },
                    )?;
                    Ok(verified.root)
                })
            }
            ModuleSource::Archive {
                spec,
                local_patches,
                root,
                module_file,
            } => {
                if self.state.publication_proof {
                    return Ok(root);
                }
                let roots = self.state.registry_roots.get_or_init(|| {
                    graph
                        .modules
                        .keys()
                        .map(|name| (name.clone(), OnceLock::new()))
                        .collect()
                });
                guarded_root_slot(&roots[repository], repository, || {
                    let (verified, _, ()) = crate::materializer::materialize_override(
                        spec,
                        local_patches,
                        self.source_cache_path()?,
                        self.repository_downloads_enabled(),
                        false,
                        |_, bytes| {
                            if bytes != module_file.as_slice() {
                                return Err(format!("archive override MODULE differs from resolved graph for repository @@{repository}"));
                            }
                            Ok(())
                        },
                    )?;
                    Ok(verified)
                })
            }
            ModuleSource::Registry {
                registry,
                name,
                version,
                module_file,
                local_patches,
                ..
            } => {
                let roots = self.state.registry_roots.get_or_init(|| {
                    graph
                        .modules
                        .keys()
                        .map(|name| (name.clone(), OnceLock::new()))
                        .collect()
                });
                let unmaterialized = roots[repository].get().is_none();
                if unmaterialized && crate::extension_speculation::active() {
                    return self.speculative_registry_root(repository);
                }
                let root = guarded_root_slot(&roots[repository], repository, || {
                    registry_source_root(
                        &self.state.options.registry_session,
                        registry,
                        name,
                        version,
                        module_file,
                        self.source_cache_path()?,
                        local_patches,
                        self.repository_downloads_enabled(),
                    )
                    .map_err(|error| {
                        format!("repository @@{repository} is not materialized: {error}")
                    })
                });
                if unmaterialized && root.is_ok() {
                    self.retry_extension_speculations();
                    // Repository speculations blocked on it too (cold-p7: a
                    // chain the pool's lane materializes it for).
                    if !crate::repository_demand::no_demand_active() {
                        self.state
                            .speculation
                            .retry(&|blocked| self.sentinel_ready(blocked));
                    }
                }
                root
            }
        }
    }

    /// Return the source repository root, not its package subdirectory.
    pub fn package_root(&self, package: &PackageId) -> Result<&Path, String> {
        self.root(&package.repository)
    }

    pub fn mapping(&self, repository: &str) -> Result<&BTreeMap<String, String>, String> {
        validate_repository_name(repository)?;
        if let Some(pinned) = self.pinned_tables() {
            return pinned
                .mappings
                .get(repository)
                .map(|mapping| &mapping.mapping)
                .ok_or_else(|| {
                    format!("the repository mapping of @@{repository} is {NOT_PINNED}")
                });
        }
        let mapping = self.unpinned_mapping(repository)?;
        if self.state.replay.is_some() {
            crate::snapshot::replay::note_lookup(|| {
                crate::snapshot::replay::Lookup::Mapping(repository.to_owned())
            });
        }
        if let Some(capture) = self.capturing() {
            capture.note_mapping(repository, mapping, || self.isolated_imports(repository));
        }
        Ok(mapping)
    }

    /// [`Self::mapping`] as one shared copy per mapping table entry (a rule
    /// context keeps its repository's mapping; an extension's, which all
    /// its generated repositories share, can hold thousands of apparent
    /// names). The lookup itself (and what it notes for the snapshot) runs
    /// every time. The entries live in this set's write-once state (catalog,
    /// prepared groups, pinned tables) and are never freed or changed while
    /// it lives, so an entry's address identifies its content. That holds
    /// for a speculative preparation too (crate::extension_speculation): a
    /// speculation using another group's preparation resolves mappings
    /// from it, and `speculative_groups` keeps every such preparation alive
    /// for the set's lifetime, also one whose commit was dropped — its
    /// address is never reused for another table.
    pub fn shared_mapping(
        &self,
        repository: &str,
    ) -> Result<Arc<BTreeMap<String, String>>, String> {
        let mapping = self.mapping(repository)?;
        let address = std::ptr::from_ref(mapping) as usize;
        let mut shared = self
            .state
            .shared_mappings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(Arc::clone(
            shared
                .entry(address)
                .or_insert_with(|| Arc::new(mapping.clone())),
        ))
    }

    fn unpinned_mapping(&self, repository: &str) -> Result<&BTreeMap<String, String>, String> {
        let catalog = &self.direct_runtime()?.catalog;
        if let Some(mapping) = catalog.owner_mappings.get(repository) {
            return Ok(mapping);
        }
        if let Some(entry) = catalog.repositories.get(repository) {
            return Ok(&entry.mapping);
        }
        let (prepared, _) = self.ordinary_repository(repository)?;
        Ok(&prepared.generated_mapping)
    }

    /// The apparent names `mapping_for_label` rejects in `repository`'s
    /// module: not in its base mapping, and the first extension usage that
    /// imports them is isolated (pinned with its mapping, so a pinned set
    /// parses exactly like this one; empty for non-module repositories).
    fn isolated_imports(&self, repository: &str) -> BTreeSet<String> {
        let mut isolated = BTreeSet::new();
        let Some(Ok(graph)) = self.state.resolved.get() else {
            return isolated;
        };
        let owner = if repository.is_empty() {
            Some((&graph.root, &graph.root_mapping))
        } else {
            graph
                .modules
                .get(repository)
                .map(|module| (&module.module, &module.mapping))
        };
        let Some((module, base)) = owner else {
            return isolated;
        };
        let mut seen = BTreeSet::new();
        for usage in &module.extension_usages {
            for import in &usage.imports {
                if (import.dev_dependency
                    && (!repository.is_empty() || self.state.options.ignore_dev_dependencies))
                    || base.contains_key(&import.local_name)
                    || !seen.insert(import.local_name.as_str())
                {
                    continue;
                }
                if usage.identity.isolation.is_some() {
                    isolated.insert(import.local_name.clone());
                }
            }
        }
        isolated
    }

    /// Catalog construction is pure metadata work. In particular, its OnceLock
    /// initializer cannot recursively demand a source root or load a definition.
    fn direct_runtime(&self) -> Result<&DirectRuntime, String> {
        if self.pinned_tables().is_some() {
            return Err(format!("the repository catalog is {NOT_PINNED}"));
        }
        let runtime = self
            .state
            .direct
            .get_or_init(|| {
                let catalog = repository_catalog::build(
                    self.resolve_graph()?,
                    self.state.options.ignore_dev_dependencies,
                )?;
                let groups = catalog
                    .groups
                    .keys()
                    .map(|id| (id.clone(), DemandSlot::new()))
                    .collect();
                let roots = catalog
                    .repositories
                    .keys()
                    .map(|name| (name.clone(), DemandSlot::new()))
                    .collect();
                let ordinary = catalog
                    .ordinary_groups
                    .keys()
                    .map(|id| (id.clone(), DemandSlot::new()))
                    .collect();
                Ok(DirectRuntime {
                    catalog,
                    groups,
                    roots,
                    ordinary,
                })
            })
            .as_ref()
            .map_err(Clone::clone);
        // Armed extension speculations start once the catalog exists (here,
        // never inside its initializer: they read it).
        if runtime.is_ok()
            && self
                .state
                .extension_speculation_armed
                .load(Ordering::Relaxed)
                > 0
            && !crate::repository_demand::no_demand_active()
        {
            self.launch_extension_speculation();
        }
        runtime
    }

    fn prepare_direct_group(&self, id: &str) -> Result<&PreparedGroup, String> {
        let runtime = self.direct_runtime()?;
        let group = runtime
            .catalog
            .groups
            .get(id)
            .ok_or_else(|| format!("unknown direct repository group {id:?}"))?;
        let slot = runtime
            .groups
            .get(id)
            .ok_or_else(|| format!("missing direct repository preparation slot {id:?}"))?;
        slot.get_or_try_init(self.state.runtime_id, &format!("prepare:{id}"), || {
            if let Some(error) = &group.owner_profile_error {
                return Err(error.clone());
            }
            let (text, symbol) = group.definition_request()?;
            // A local rule's replay loads this definition again from pinned
            // roots and mappings (crate::snapshot::replay).
            let pinning = self.replay_scope();
            let label = self.parse(text, &group.owner, "")?;
            let loaded = loading::load_shared_definition_module_in(
                Arc::new(self.clone()),
                &label,
                symbol,
                true,
            )?;
            drop(pinning);
            let definition = repository_rule::unpack(&loaded.value)
                .map_err(|error| format!("repository rule {label}%{symbol}: {error}"))?;
            // An innate usage validates every declaration before executing even
            // its first callback, including declarations not otherwise demanded.
            // Reserve the whole group's copied defaults and supplied payloads
            // before binding any declaration. A budget per invocation would
            // miss amplification by many name-only uses of one large default.
            let mut budget = crate::repository_budget::HostBudget::default();
            for declaration in &group.declarations {
                budget.schema(&definition.schema)?;
                definition.environ.charge(&mut budget)?;
                budget.string(&declaration.canonical_name)?;
                budget.node()?;
                for (name, value) in &declaration.attributes {
                    budget.string(name)?;
                    budget.json(value, 0)?;
                }
            }
            let attributes = group
                .declarations
                .iter()
                .map(|declaration| {
                    repository_rule::bind_attributes_where(
                        &definition,
                        &declaration.attributes,
                        &declaration.canonical_name,
                        |text| self.parse(text, &group.owner, ""),
                        &format!("to the {}", self.module_display(&group.owner)),
                    )
                    .map_err(|error| {
                        format!("repository @@{}: {error}", declaration.canonical_name)
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(PreparedGroup {
                definition,
                loaded,
                label,
                attributes,
                source_entries: std::sync::OnceLock::new(),
            })
        })
    }

    /// Step C worker probe for a direct repository: compute the digest-form
    /// specification WITHOUT evaluating the defining `.bzl` (the shared
    /// BzlCache can only serve already-evaluated modules — checked through
    /// `ReuseSources` hashes, pure stats/reads of files whose roots are
    /// already materialized), then `try_reuse`. Any doubt → `Ok(None)`
    /// (sentinel; coordinator fetches inline, exactly as before Step C).
    fn try_reuse_direct(
        &self,
        canonical: &str,
        entry: &crate::repository_catalog::DirectRepository,
    ) -> Result<Option<PathBuf>, String> {
        // Before and after: a speculation that starts while this probe runs
        // may publish the tree it reads (crate::repository_speculation).
        if self.state.speculation.hides(canonical) {
            return Ok(self.published_after_speculation(canonical));
        }
        let reused = self.try_reuse_direct_unhidden(canonical, entry)?;
        if reused.is_none() && waits_for_dependencies() {
            return Ok(self.published_after_requested_speculation(canonical));
        }
        Ok(reused.filter(|_| !self.state.speculation.hides(canonical)))
    }

    /// A reuse-only probe of `canonical` found a speculation executing it
    /// (crate::repository_speculation). The probe of a load the build
    /// commits (crate::repository_demand::committed_unit: a target
    /// pattern's package) waits for it instead of aborting its unit — the
    /// unit's re-run would only find what the speculation publishes — and
    /// serves the root it published, if it published one (a speculation
    /// that printed stays the coordinator's). `None` otherwise: a miss.
    fn published_after_speculation(&self, canonical: &str) -> Option<PathBuf> {
        if !crate::repository_demand::committed_unit_active() && !waits_for_dependencies() {
            return None;
        }
        // (A speculation waits as for a dependency it requests.)
        let wait = if waits_for_dependencies() {
            DEPENDENCY_WAIT
        } else {
            SPECULATION_WAIT
        };
        let started = std::time::Instant::now();
        let deadline = started + wait;
        let kind = if waits_for_dependencies() {
            "running"
        } else {
            "unit"
        };
        // A speculation's worker parks while it waits: the pool runs others
        // (one that cannot park does not wait).
        let Some(finished) = self.state.speculation.parked(|| {
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if self
                    .state
                    .speculation
                    .wait_running(canonical, left.min(DEPENDENCY_POLL))
                {
                    break true;
                }
                if left <= DEPENDENCY_POLL || crate::repository_speculation::cancelled() {
                    break false;
                }
            }
        }) else {
            crate::repository_speculation::note_dependency_wait(
                "skipped",
                canonical,
                std::time::Duration::ZERO,
                false,
                false,
            );
            return None;
        };
        let root = finished.then(|| self.published_root(canonical)).flatten();
        crate::repository_speculation::note_dependency_wait(
            kind,
            canonical,
            started.elapsed(),
            !finished && std::time::Instant::now() >= deadline,
            root.is_some(),
        );
        root
    }

    /// The root a speculation published for `canonical` (into the group's
    /// speculative preparation when only that exists and this thread may
    /// use it), if any.
    fn published_root(&self, canonical: &str) -> Option<PathBuf> {
        let runtime = self.direct_runtime().ok()?;
        let slot = match runtime.roots.get(canonical) {
            Some(slot) => slot,
            None => {
                let (prefix, name) = canonical.rsplit_once('+')?;
                let id = runtime.catalog.ordinary_routes.get(prefix)?;
                let prepared = runtime
                    .ordinary
                    .get(id)
                    .and_then(DemandSlot::ready)
                    .map(|prepared| &**prepared)
                    .or_else(|| self.adopt_speculated_group(id))?;
                &prepared.repositories.get(name)?.root
            }
        };
        slot.ready().cloned()
    }

    /// A repository speculation, or an extension evaluated ahead, probes
    /// `canonical` and finds nothing to reuse: instead of aborting at once
    /// (and running again, with whatever it did before, once `canonical`
    /// is there — a rule's `execute()` twice), it requests `canonical`
    /// ahead ([`Self::request_blocker_ahead`]) and waits
    /// ([`DEPENDENCY_WAIT`]) while that speculation is queued or runs, as
    /// Bazel's fetch blocks on a dependency it needs; then the root it
    /// published, if any (the probe misses otherwise: the sentinel).
    fn published_after_requested_speculation(&self, canonical: &str) -> Option<PathBuf> {
        if !self.ahead() {
            return None;
        }
        self.request_blocker_ahead(&format!(
            "{}: runtime {}:repository:{canonical} is unfetched",
            crate::repository_demand::NEEDS_REPOSITORY,
            self.state.runtime_id
        ));
        let _ = self.state.speculation.requeue_blocked(canonical);
        // The next free worker runs it (workers waiting for it would hold
        // the pool while it sits behind the queue).
        self.state.speculation.prioritize(canonical);
        let started = std::time::Instant::now();
        let deadline = started + DEPENDENCY_WAIT;
        // A speculation's worker parks while it waits: the pool runs others
        // (one that cannot park does not wait).
        let Some(root) = self.state.speculation.parked(|| {
            // (A speculation in flight progresses without the coordinator.)
            while self.state.speculation.in_flight(canonical)
                && std::time::Instant::now() < deadline
                && !crate::repository_speculation::cancelled()
            {
                let _ = self.state.speculation.wait_settled(
                    canonical,
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .min(DEPENDENCY_POLL),
                );
            }
            // The coordinator evaluates it now: its root, once there.
            while self.published_root(canonical).is_none()
                && std::time::Instant::now() < deadline
                && !dependency_wait_ends()
                && self.root_slot_evaluating(canonical)
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.published_root(canonical)
        }) else {
            crate::repository_speculation::note_dependency_wait(
                "skipped",
                canonical,
                std::time::Duration::ZERO,
                false,
                false,
            );
            return None;
        };
        crate::repository_speculation::note_dependency_wait(
            "requested",
            canonical,
            started.elapsed(),
            std::time::Instant::now() >= deadline,
            root.is_some(),
        );
        root
    }

    /// Whether the root slot of `canonical` (the coordinator's, or its
    /// group's speculative preparation's) is being evaluated.
    fn root_slot_evaluating(&self, canonical: &str) -> bool {
        let Ok(runtime) = self.direct_runtime() else {
            return false;
        };
        if let Some(slot) = runtime.root_slot(canonical) {
            return slot.evaluating();
        }
        canonical
            .rsplit_once('+')
            .and_then(|(prefix, name)| {
                let id = runtime.catalog.ordinary_routes.get(prefix)?;
                self.speculated_group(id)?.repositories.get(name)
            })
            .is_some_and(|repository| repository.root.evaluating())
    }

    fn try_reuse_direct_unhidden(
        &self,
        canonical: &str,
        entry: &crate::repository_catalog::DirectRepository,
    ) -> Result<Option<PathBuf>, String> {
        let runtime = self.direct_runtime()?;
        let group = &runtime.catalog.groups[&entry.group_id];
        if group.owner_profile_error.is_some() {
            return Ok(None);
        }
        let Some(prepared) = runtime.groups.get(&entry.group_id).and_then(|s| s.ready()) else {
            return Ok(None);
        };
        let attributes = &prepared.attributes[entry.declaration_index];
        if prepared.definition.local {
            return Ok(None); // local rules never reuse across invocations
        }
        // Per-repository frame only: the group's cached source-digest
        // entries + this repo's attributes/mappings (review R1). No deep
        // copy of the closure, no re-hash of source bytes.
        let spec_key = self.direct_spec_key(prepared, group, attributes)?;
        let workspace = crate::observed_fs::canonicalize(self.main_root())
            .map_err(|e| format!("cannot resolve workspace root: {e}"))?;
        let workspace_text = crate::repository_warm::workspace_text(&workspace);
        let validating = self.clone();
        let reused = crate::repository_store::try_reuse_in(
            self.source_cache_path()?,
            canonical,
            &spec_key,
            Some(&workspace_text),
            move |tree, recorded| {
                crate::repository_warm::unchanged(&validating, &workspace, tree, recorded)
            },
        )?;
        if let Some(root) = &reused {
            self.record_publication(
                canonical,
                crate::repository_publication::Origin::DirectV2,
                &spec_key,
                root,
            );
        }
        Ok(reused)
    }

    /// The direct spec key, streamed: per-repo fields + the group's
    /// once-computed digest entries. No closure `Value` is built.
    fn direct_spec_key(
        &self,
        prepared: &PreparedGroup,
        group: &crate::repository_catalog::DirectGroup,
        attributes: &BTreeMap<String, AttrValue>,
    ) -> Result<String, String> {
        let entries = prepared.source_entries()?;
        crate::repository_warm::specification_digest_streaming(
            self,
            |out: &mut crate::repository_store::CountWriter| {
                write_direct_provenance(out, group, prepared, attributes, entries)
            },
            |out: &mut crate::repository_store::SeededDigestWriter| {
                write_direct_provenance(out, group, prepared, attributes, entries)
            },
            &prepared.definition.environ,
        )
    }

    fn direct_root(&self, canonical: &str) -> Result<&Path, String> {
        let runtime = self.direct_runtime()?;
        let entry = runtime.catalog.repositories.get(canonical).ok_or_else(|| {
            format!("unknown canonical repository @@{canonical}; extension repository not materialized or module not selected")
        })?;
        let slot = runtime
            .roots
            .get(canonical)
            .ok_or_else(|| format!("missing direct repository root slot @@{canonical}"))?;
        // Claim before preparation: definitions can themselves be generated,
        // and a recursive definition demand must encounter our cycle guard.
        // Step C: on a worker, the probe arm may serve a warm publication
        // (reads plus at most an idempotent manifest refresh, via
        // `try_reuse_direct`) without preparing the group. The roots its
        // recorded-input check obtains are stored with the publication
        // (W6 review F2 follow-up; `DirectRuntime::mark_sequential`).
        slot.get_or_probe_obtaining(
            self.state.runtime_id,
            &format!("repository:{canonical}"),
            || UnitRoots::during(|| self.try_reuse_direct(canonical, entry)),
            || {
                let prepared = {
                    let _m = crate::repository_store::timing::mark(
                        &crate::repository_store::timing::PHASES.prepare_group,
                    );
                    self.prepare_direct_group(&entry.group_id)?
                };
                // Executed already by a speculation (parallel fetching,
                // crate::repository_speculation): committed here, where the
                // sequential engine executes the rule.
                if (!prepared.definition.local || self.eval_local_requested(canonical))
                    && let Some(outcome) = self.state.speculation.take(canonical)
                    && let Some(root) = self.commit_adopting(*outcome)
                {
                    return Ok(root);
                }
                self.materialize_direct(canonical, entry, prepared)
            },
        )
        .inspect(|_| {
            self.note_root_obtained(runtime, canonical, slot);
            self.retry_root_blocked();
        })
        .map(PathBuf::as_path)
    }

    /// Execute (or reuse) the direct repository `canonical` (`entry`) of the
    /// prepared group `prepared`: the evaluation of its root slot, on the
    /// coordinator or — non-local rules only — on a speculation worker
    /// ([`Self::speculation_job`]).
    fn materialize_direct(
        &self,
        canonical: &str,
        entry: &crate::repository_catalog::DirectRepository,
        prepared: &PreparedGroup,
    ) -> Result<PathBuf, String> {
        let runtime = self.direct_runtime()?;
        let group = &runtime.catalog.groups[&entry.group_id];
        let declaration = &group.declarations[entry.declaration_index];
        let attributes = &prepared.attributes[entry.declaration_index];
        // Digest-form specification (Step A + review R1): the spec
        // key streams the group's ONCE-computed source-digest
        // entries + this repo's attributes/mappings. The full
        // provenance bytes are serialized LAZILY, only on the
        // execute path inside materialize (closure runs there).
        let spec_key = {
            let _m = crate::repository_store::timing::mark(
                &crate::repository_store::timing::PHASES.spec_serialize,
            );
            self.direct_spec_key(prepared, group, attributes)?
        };
        // Hidden diagnostic (N62 cold-variance hunt,
        // BAZEL_RS_DEBUG_PROVENANCE=1): provenance bytes per
        // repository, so two cold runs can be diffed field by field.
        // Only computed when the diagnostic is requested (lazy
        // provenance otherwise stays unserialized on reuse paths).
        if std::env::var_os("BAZEL_RS_DEBUG_PROVENANCE").is_some()
            && !crate::repository_speculation::active()
        {
            let provenance = direct_provenance_bytes(prepared, group, attributes)?;
            eprintln!(
                "PROVENANCE {canonical} {}",
                String::from_utf8_lossy(&provenance)
            );
        }
        crate::repository_store::timing::count_spec(spec_key.len() as u64, 0);
        let workspace = crate::observed_fs::canonicalize(self.main_root())
            .map_err(|e| format!("cannot resolve workspace root: {e}"))?;
        let workspace_text = crate::repository_warm::workspace_text(&workspace);
        let this = Arc::new(self.clone());
        let validating = Arc::new(self.clone());
        // A local rule never reuses a publication across invocations:
        // Bazel's RepositoryFetchFunction.shouldUseCachedRepoContents
        // keeps local repositories refetching while fetching is
        // enabled, and every native invocation is a fresh server —
        // their unrecorded dependencies (which/execute/executed-file
        // reads) make stale reuse dangerous.
        let local = prepared.definition.local;
        let provenance = move || direct_provenance_bytes(prepared, group, attributes);
        // A local execution's observations for its replay record.
        let observed = std::cell::RefCell::new(None);
        let observed_by = &observed;
        let execute = move |stage: &Path| {
            let started = std::time::Instant::now();
            let pinning = if local { this.replay_scope() } else { None };
            let executed = crate::repository_ctx::execute(
                this.clone(),
                &prepared.definition,
                &prepared.loaded.functions,
                attributes,
                canonical,
                &declaration.name,
                &prepared.label,
                stage,
            )?;
            drop(pinning);
            speculation_order_check()?;
            if local {
                *observed_by.borrow_mut() =
                    Some(LocalObservation::of(&executed, started.elapsed()));
            } else {
                taint_printed_output(canonical, &executed);
            }
            let inputs =
                crate::host_os::repository_inputs(this.host()?.as_ref(), &executed.inputs)?;
            let recorded =
                crate::repository_warm::record(&executed.inputs, &executed.watch_names, stage)?;
            let resolved = executed
                .resolved
                .iter()
                .filter_map(|name| {
                    this.root(name)
                        .ok()
                        .map(|root| (name.clone(), root.to_path_buf()))
                })
                .collect();
            Ok(crate::repository_store::Executed {
                inputs,
                recorded,
                resolved,
                reproducible: executed.reproducible,
            })
        };
        if local {
            let (root, execution) = crate::repository_store::materialize_local(
                self.source_cache_path()?,
                canonical,
                &spec_key,
                provenance,
                execute,
            )?;
            // A local rule executes on every run (PERF-REPO).
            crate::repository_store::timing::record_local_execution(canonical);
            self.record_local_execution(
                canonical,
                crate::repository_publication::Origin::DirectV2,
                &spec_key,
                &declaration.name,
                || {
                    let (_, symbol) = group.definition_request()?;
                    Ok(crate::snapshot::replay::DefinitionSource::Direct {
                        label: prepared.label.clone(),
                        symbol: symbol.to_owned(),
                    })
                },
                &prepared.definition,
                &prepared.label,
                attributes,
                &root,
                execution,
                observed.into_inner(),
            );
            return Ok(root);
        }
        let eligible =
            crate::remote_repo_cache::skipped(&prepared.definition.identity, attributes).is_none();
        crate::remote_repo_cache::with_policy(eligible, || {
            crate::repository_store::materialize_lazy_in(
                self.source_cache_path()?,
                canonical,
                &spec_key,
                Some(&workspace_text),
                provenance,
                move |tree, recorded| {
                    crate::repository_warm::unchanged(&validating, &workspace, tree, recorded)
                },
                execute,
            )
        })
        .map(|(root, _)| {
            self.record_publication(
                canonical,
                crate::repository_publication::Origin::DirectV2,
                &spec_key,
                &root,
            );
            root
        })
    }

    fn prepare_ordinary_group(&self, id: &str) -> Result<&PreparedOrdinary, String> {
        let prepared = self.evaluate_ordinary_group(id)?;
        match &prepared.import_error {
            Some(error) => Err(error.clone()),
            None => Ok(prepared),
        }
    }

    /// [`Self::prepare_ordinary_group`] without the import check
    /// (SingleExtensionValue.evalKey).
    fn evaluate_ordinary_group(&self, id: &str) -> Result<&PreparedOrdinary, String> {
        let runtime = self.direct_runtime()?;
        let group = runtime
            .catalog
            .ordinary_groups
            .get(id)
            .ok_or_else(|| format!("unknown ordinary extension group {id:?}"))?;
        let slot = runtime
            .ordinary
            .get(id)
            .ok_or_else(|| format!("missing ordinary extension preparation slot {id:?}"))?;
        // Another group's speculative preparation uses this group's
        // speculative one (crate::extension_speculation; its commit checks
        // that the coordinator commits that very preparation).
        if slot.ready().is_none()
            && let Some(prepared) = self.adopt_speculated_group(id)
        {
            return Ok(prepared);
        }
        let prepared = slot.get_or_try_init(
            self.state.runtime_id,
            &format!("prepare:ordinary:{id}"),
            || {
                let _span = crate::timeline::span("extension", || id.to_owned());
                // Prepared ahead already (crate::extension_speculation):
                // committed here, where the sequential engine prepares it.
                if let Some(mut outcome) = self.state.extension_speculation.take(id) {
                    let chained = !outcome.adopted.is_empty();
                    let warnings = std::mem::take(&mut outcome.warnings);
                    let entry = outcome.lock.entry.clone();
                    let committed = self.commit_extension_speculation(group, *outcome);
                    if committed.is_none() {
                        // Dropped: the coordinator's evaluation hits the
                        // blobs it downloaded, and prints their warnings.
                        warnings.release();
                        self.note_drop_reason(id, group, &entry);
                    }
                    self.state
                        .extension_speculation
                        .note_commit(committed.is_some(), chained);
                    if let Some(committed) = committed {
                        return committed;
                    }
                }
                self.compute_ordinary(id, runtime, group, None)
                    .map(Arc::new)
            },
        );
        if let Ok(prepared) = &prepared
            && !crate::repository_demand::no_demand_active()
        {
            self.evict_dropped_group(id, prepared);
        }
        if prepared.is_ok() {
            // The loads a file entered before this group was prepared
            // (`warm_loads`) can execute ahead now.
            let pending = lock_ignoring_poison(&self.state.pending_speculation).remove(id);
            for canonical in pending.unwrap_or_default() {
                self.state.speculation.request(&canonical);
            }
            self.retry_extension_speculations();
        }
        prepared.map(|prepared| &**prepared)
    }

    /// The preparation of the extension group `group` (SingleExtensionValue
    /// .evalKey): on the coordinator at the group's demand, or on an
    /// extension speculation's worker (crate::extension_speculation), then
    /// with `speculated` receiving what the commit re-checks — an
    /// evaluation that does not reuse the lockfile entry is not speculated,
    /// and the lockfile is only read.
    fn compute_ordinary(
        &self,
        id: &str,
        runtime: &DirectRuntime,
        group: &repository_catalog::OrdinaryGroup,
        speculated: Option<&mut Option<SpeculatedLock>>,
    ) -> Result<PreparedOrdinary, String> {
        for participant in &group.participants {
            if let Some(error) = &participant.source_profile_error {
                return Err(error.clone());
            }
        }
        let pinning = self.replay_scope();
        let loaded = loading::load_shared_definition_module_in(
            Arc::new(self.clone()),
            &group.label,
            &group.symbol,
            false,
        )?;
        drop(pinning);
        let mut preparation_budget = crate::repository_budget::HostBudget::unbounded();
        for (label, source) in &loaded.sources {
            preparation_budget.string(label)?;
            preparation_budget.bytes(source.bytes.len())?;
            for (apparent, canonical) in &source.mapping {
                preparation_budget.string(apparent)?;
                preparation_budget.string(canonical)?;
            }
        }
        let definition = crate::module_extension::unpack(&loaded.value).map_err(|error| {
            format!("module extension {}%{}: {error}", group.label, group.symbol)
        })?;
        let host = self.host()?;
        let host_factors = host.factors(
            definition.os_dependent,
            definition.arch_dependent,
            &mut preparation_budget,
        )?;
        // SingleExtensionEvalFunction.compute (Bazel 9.3:144-318): a valid
        // lockfile entry is used instead of running the extension.
        let mut loaded = loaded;
        let lock = self.extension_lock(group, &definition, &loaded, host_factors.lockfile_key())?;
        let reused = match &lock {
            Some(lock) => self.reusable_lock_entry(lock)?,
            None => None,
        };
        // An evaluation's analysis-snapshot taint, held until its result
        // is re-probed ([`EvaluatedTaint`]).
        let mut evaluated_taint: Option<EvaluatedTaint> = None;
        // An evaluation ahead of its sequential position (cold-eval P4b):
        // its taint's detail and network sink, and its first held write,
        // kept for the commit (never a taint here: an outcome nobody takes
        // shows nothing).
        let mut held_taint: Option<(String, Option<Arc<crate::observed_fs::NetworkSink>>, usize)> =
            None;
        let (recorded_repositories, metadata, execution) = match &reused {
            Some(entry) => {
                let (recorded, functions) = self.repositories_from_lock_entry(entry)?;
                loaded.functions.extend(functions);
                let metadata = crate::lockfile_extensions::member(entry, "moduleExtensionMetadata")
                    .map(crate::lockfile_extensions::metadata_from_json)
                    .transpose()?;
                (recorded, metadata, None)
            }
            None => {
                // Only a reusable lockfile entry is prepared ahead, unless
                // the evaluator's pool asked for the evaluation ahead and
                // its result can be recorded silently at the commit (a
                // lockfile that writes; cold-eval P4b).
                if speculated.is_some() {
                    if !EVALUATE_AHEAD.with(std::cell::Cell::get) {
                        return Err(INELIGIBLE.to_owned());
                    }
                    if self.state.publication_proof
                        || !lock.as_ref().is_some_and(|lock| lock.mode.writes())
                    {
                        return Err(NOT_KEPT.to_owned());
                    }
                }
                if self.state.publication_proof {
                    return Err(
                        "publication proof requires a currently valid extension lock entry".into(),
                    );
                }
                // Re-probed once its result is recorded when the next
                // command could reuse it: a lockfile mode that writes the
                // hidden lockfile, a window that may be saved.
                let reprobes = lock.as_ref().is_some_and(|lock| lock.mode.writes())
                    && crate::observed_fs::reprobes_executions()
                    && self
                        .state
                        .options
                        .registry_session
                        .session()
                        .is_some_and(|session| session.writes_hidden_lockfile());
                let detail = format!("{}%{}", group.label, group.symbol);
                let network = if speculated.is_some() {
                    let network = reprobes.then(Arc::default);
                    held_taint = Some((detail, network.clone(), crate::ui::deferred_count()));
                    network
                } else {
                    evaluated_taint
                        .insert(EvaluatedTaint::new(detail, reprobes))
                        .network
                        .clone()
                };
                let facts = lock
                    .as_ref()
                    .map(|lock| lock.facts.clone())
                    .unwrap_or_default();
                let tainted = crate::observed_fs::tainted_section();
                let _evaluating = speculated.is_some().then(|| {
                    struct Evaluating(bool);
                    impl Drop for Evaluating {
                        fn drop(&mut self) {
                            EVALUATING_AHEAD.with(|ahead| ahead.set(self.0));
                        }
                    }
                    Evaluating(EVALUATING_AHEAD.with(|ahead| ahead.replace(true)))
                });
                // Its downloads taint the run as such — settled with its
                // re-probe —, never as a running repository rule's (an
                // extension evaluated while one executes:
                // crate::observed_fs::NetworkSink).
                let (executed, failed) = crate::extension_ctx::with_failed_inputs(|| {
                    crate::observed_fs::with_network_sink(network, || {
                        crate::extension_ctx::execute(
                            Arc::new(self.clone()),
                            &definition,
                            &loaded.functions,
                            &group.label,
                            &group.symbol,
                            &group.prefix,
                            &group.participants,
                            group.root_has_non_dev_dependency,
                            facts,
                        )
                    })
                });
                let mut execution = match executed {
                    Ok(execution) => execution,
                    Err(error) => {
                        // An evaluation ahead that failed: kept for its
                        // commit, which fails the group where the sequential
                        // engine evaluates it, while what it read is
                        // current (a demand it could not make is a block).
                        if let (Some(held), Some(failed), Some(lock)) =
                            (held_taint.take(), failed, lock.as_ref())
                            && speculated.is_some()
                            && !crate::repository_demand::is_needs_repository(&error)
                        {
                            let execution = crate::extension_ctx::ExtensionExecution {
                                repositories: Vec::new(),
                                modules: Vec::new(),
                                inputs: failed.inputs,
                                metadata: None,
                                tag_repo_mappings: failed.tag_repo_mappings,
                            };
                            if let Some(entry) = self.evaluated_lock_entry(
                                lock,
                                &execution,
                                &loaded,
                                None,
                                Vec::new(),
                            ) {
                                let (detail, network, start) = held;
                                let printed = crate::ui::deferred_count() > start;
                                let factors = lock.factors.clone();
                                FAILED_AHEAD.with(|failed| {
                                    *failed.borrow_mut() = Some(SpeculatedLock {
                                        definition,
                                        factors,
                                        entry,
                                        evaluated: Some(Arc::new(EvaluatedAhead {
                                            lock: lock.clone(),
                                            execution,
                                            specs: Vec::new(),
                                            generated_order: Vec::new(),
                                            explicit_attributes: BTreeMap::new(),
                                            detail,
                                            network: std::sync::Mutex::new(network),
                                            printed,
                                            failure: Some(error.clone()),
                                            loaded: Some(loaded),
                                        })),
                                    })
                                });
                            }
                        }
                        return Err(error);
                    }
                };
                drop(tainted);
                let recorded = std::mem::take(&mut execution.repositories);
                (recorded, execution.metadata.clone(), Some(execution))
            }
        };
        // RepoRule.instantiate stores only explicitly specified, non-None
        // attributes, in call order (bazel/repository/RepoRule.java:110-117).
        let explicit_attributes: BTreeMap<String, Vec<String>> = recorded_repositories
            .iter()
            .map(|recorded| {
                let names = recorded
                    .order
                    .iter()
                    .filter(|name| {
                        !crate::lockfile_extensions::LEGACY_BUILTIN_ATTRIBUTES
                            .contains(&name.as_str())
                            && !matches!(
                                recorded.attributes.get(name.as_str()),
                                None | Some(crate::extension_calls::RecordedValue::None)
                            )
                    })
                    .cloned()
                    .collect();
                (recorded.name.clone(), names)
            })
            .collect();

        // The requested extension host owns this mapping, not its first
        // importing MODULE. Install all siblings before binding any spec.
        let host_mapping = self.mapping(&group.label.repository)?;
        for (apparent, canonical) in host_mapping {
            preparation_budget.string(apparent)?;
            preparation_budget.string(canonical)?;
        }
        let mut generated_mapping = host_mapping.clone();
        let mut names = BTreeSet::new();
        // generatedRepoSpecs.keySet(): creation order, for metadata fixups.
        let mut generated_order = Vec::new();
        for recorded in &recorded_repositories {
            preparation_budget.string(&recorded.name)?;
            preparation_budget.bytes(group.prefix.len())?;
            crate::bzlmod::validate_repo_name(&recorded.name).map_err(|e| e.to_string())?;
            if !names.insert(recorded.name.clone()) {
                return Err(format!(
                    "duplicate generated repository {:?}",
                    recorded.name
                ));
            }
            let canonical = format!("{}+{}", group.prefix, recorded.name);
            validate_repository_name(&canonical)?;
            let (prefix, _) = canonical
                .rsplit_once('+')
                .ok_or_else(|| format!("invalid generated repository @@{canonical}"))?;
            if runtime
                .catalog
                .ordinary_routes
                .get(prefix)
                .map(String::as_str)
                != Some(id)
            {
                return Err(format!(
                    "ambiguous ordinary extension route for @@{canonical}"
                ));
            }
            if self.resolve_graph()?.modules.contains_key(&canonical)
                || runtime.catalog.repositories.contains_key(&canonical)
            {
                return Err(format!(
                    "generated repository canonical name collision: @@{canonical}"
                ));
            }
            generated_mapping.insert(recorded.name.clone(), canonical);
            generated_order.push(recorded.name.clone());
        }
        // The root module's override_repo / inject_repo entries win
        // (ModuleExtensionEvalStarlarkThreadContext.createRepos and
        // ModuleExtensionRepoMappingEntriesFunction, Bazel 9.3: putAll last).
        for repo_override in &group.repo_overrides {
            generated_mapping.insert(
                repo_override.overridden.clone(),
                repo_override.canonical.clone(),
            );
        }
        let mut repositories = BTreeMap::new();
        let resolution_budget =
            std::cell::RefCell::new(crate::repository_budget::HostBudget::unbounded());
        for recorded in recorded_repositories {
            // Charge omitted defaults and supplied values before the binder
            // expands either into another owned attribute map.
            preparation_budget.schema(&recorded.definition.schema)?;
            recorded
                .definition
                .environ
                .charge(&mut preparation_budget)?;
            for (name, value) in &recorded.attributes {
                preparation_budget.string(name)?;
                preparation_budget.recorded(value, 0)?;
            }
            let canonical_name = format!("{}+{}", group.prefix, recorded.name);
            let attributes = repository_rule::bind_recorded_attributes_where(
                &recorded.definition,
                &recorded.attributes,
                &canonical_name,
                |text| {
                    resolution_budget
                        .borrow_mut()
                        .bytes(Label::resolution_size_bound(
                            text,
                            &group.label.repository,
                            &group.label.package,
                            &generated_mapping,
                        ))?;
                    Label::parse_in(
                        text,
                        &group.label.repository,
                        &group.label.package,
                        &generated_mapping,
                    )
                },
                &format!(
                    "in the extension '{}%{}'",
                    group.label.canonical_starlark(),
                    group.symbol
                ),
            )
            .map_err(|error| format!("repository @@{canonical_name}: {error}"))?;
            let explicit = explicit_attributes
                .get(&recorded.name)
                .cloned()
                .unwrap_or_default();
            repositories.insert(
                recorded.name.clone(),
                OrdinaryRepository {
                    definition: recorded.definition,
                    attributes,
                    explicit,
                    original_name: recorded.name,
                    canonical_name,
                    root: DemandSlot::new(),
                },
            );
        }
        let mut evaluated_ahead = None;
        if let Some(lock) = &lock {
            let specs = generated_order
                .iter()
                .map(|name| {
                    let repository = &repositories[name];
                    let mut attributes = Vec::new();
                    for attribute in &explicit_attributes[name] {
                        if let Some(value) = repository.attributes.get(attribute) {
                            attributes.push((
                                attribute.clone(),
                                crate::lockfile_extensions::attribute_json(value)?,
                            ));
                        }
                    }
                    Ok((
                        name.clone(),
                        crate::lockfile::Json::Object(vec![
                            (
                                "repoRuleId".into(),
                                crate::lockfile::Json::String(
                                    crate::lockfile_extensions::repo_rule_id(
                                        &repository.definition.identity,
                                    )?,
                                ),
                            ),
                            (
                                "attributes".into(),
                                crate::lockfile::Json::Object(attributes),
                            ),
                        ]),
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            // A speculation only reads the lockfile: its commit records
            // (an evaluation ahead: the entry it will record).
            let recorded_entry = if speculated.is_some() {
                if let (Some(held), Some(execution)) = (held_taint.take(), execution.as_ref()) {
                    let entry = self
                        .evaluated_lock_entry(
                            lock,
                            execution,
                            &loaded,
                            metadata.as_ref(),
                            specs.clone(),
                        )
                        .ok_or_else(|| NOT_KEPT.to_owned())?;
                    evaluated_ahead = Some((
                        entry,
                        specs,
                        held,
                        crate::ui::deferred_count(),
                        generated_order.clone(),
                        explicit_attributes.clone(),
                    ));
                } else {
                    drop(specs);
                }
                None
            } else {
                self.record_extension_lock(
                    lock,
                    reused.as_ref(),
                    execution.as_ref(),
                    &loaded,
                    metadata.as_ref(),
                    specs,
                )?
            };
            if let (Some(pending), Some(entry)) = (evaluated_taint.take(), recorded_entry) {
                pending.reprobe(
                    self,
                    lock,
                    &entry,
                    &ReprobedGroup {
                        group,
                        generated_mapping: &generated_mapping,
                        generated_order: &generated_order,
                        repositories: &repositories,
                        explicit_attributes: &explicit_attributes,
                        metadata: metadata.as_ref(),
                    },
                );
            }
        }
        drop(evaluated_taint);
        // SingleExtensionEvalFunction.createSingleExtensionValue (Bazel
        // 9.3:455-487) then SingleExtensionFunction.java:53: metadata errors
        // fail the evaluation; the fixup warning precedes the import check.
        if let (Some(metadata), Some(root_usage)) = (&metadata, &group.root_usage) {
            match crate::extension_metadata::generate_fixup(metadata, root_usage, &generated_order)
            {
                // SingleExtensionFunction reports the fixup; `mod tidy`
                // reads the eval-only value, which does not.
                Ok(Some(fixup)) if !self.state.eval_only.load(Ordering::Relaxed) => {
                    crate::ui::note(&fixup.warning())
                }
                Ok(Some(_)) => {}
                Ok(None) => {}
                Err(message) => {
                    return Err(format!(
                        "{message}\nerror evaluating module extension {} in {}",
                        group.symbol, group.label,
                    ));
                }
            }
        }
        // Missing imports invalidate the complete usage even if that alias
        // was never requested. Nothing from this group is published yet.
        let mut imports = Vec::new();
        let mut source_guards = Vec::new();
        let mut import_error = None;
        for participant in &group.participants {
            preparation_budget.string(&participant.owner)?;
            source_guards.push(serde_json::json!({
                "owner": participant.owner,
                "source_profile_error": participant.source_profile_error,
            }));
            for import in &participant.imports {
                preparation_budget.string(&import.local_name)?;
                preparation_budget.string(&import.exported_name)?;
                if group.repo_override(&import.exported_name).is_some() {
                    // Imported as the overriding repository (the import
                    // check skips overridden names, SingleExtensionFunction
                    // .java:55-60).
                    continue;
                }
                if !repositories.contains_key(&import.exported_name) {
                    import_error.get_or_insert_with(|| format!(
                            "module extension {}%{} did not declare imported repository {:?} (alias @{} in MODULE owner {:?})",
                            group.label, group.symbol, import.exported_name, import.local_name, participant.owner,
                        ));
                    continue;
                }
                imports.push(serde_json::json!({
                    "owner": participant.owner,
                    "local_name": import.local_name,
                    "exported_name": import.exported_name,
                    "dev_dependency": import.dev_dependency,
                }));
            }
        }
        // SingleExtensionFunction.java:76-105: overrides apply as declared.
        for repo_override in &group.repo_overrides {
            let exists = repositories.contains_key(&repo_override.overridden);
            let display_id = || format!("{}%{}", group.label.canonical_starlark(), group.symbol);
            if exists && !repo_override.must_exist {
                import_error.get_or_insert_with(|| format!(
                    "module extension {} generates repository \"{}\", yet it is injected via inject_repo() at {}. Use override_repo() instead to override an existing repository.",
                    display_id(), repo_override.overridden, repo_override.location,
                ));
            } else if !exists && repo_override.must_exist {
                import_error.get_or_insert_with(|| format!(
                    "module extension {} does not generate repository \"{}\", yet it is overridden via override_repo() at {}. Use inject_repo() instead to inject a new repository.",
                    display_id(), repo_override.overridden, repo_override.location,
                ));
            }
            // The generated repositories' mapping (and so their identity)
            // includes the override.
            imports.push(serde_json::json!({
                "overridden": repo_override.overridden,
                "canonical": repo_override.canonical,
            }));
        }
        // With a lockfile, an extension result may be evaluated or taken
        // from MODULE.bazel.lock; generated repositories then depend only
        // on what the result determines (each its own spec, the group's
        // sources and imports), so both paths give the same identity. Without one, the evaluation's
        // bound tags and recorded inputs are kept (previous identities).
        let no_inputs = crate::repository_ctx::ExecutionInputs::default();
        let evaluated = execution.as_ref().filter(|_| lock.is_none());
        let inputs = evaluated.map_or(&no_inputs, |execution| &execution.inputs);
        let modules = evaluated.map_or(&[][..], |execution| &execution.modules[..]);
        let closure = closure_value(&loaded)?;
        let provenance = bounded_provenance(
            &OrdinaryProvenance {
                profile: ORDINARY_PROFILE,
                public_label: group.label.to_string(),
                symbol: &group.symbol,
                prefix: &group.prefix,
                sources: &closure,
                tag_classes: &definition.tag_classes,
                modules,
                source_guards: &source_guards,
                root_has_non_dev_dependency: group.root_has_non_dev_dependency,
                imports: &imports,
                host_factors,
                extension_inputs: (!inputs.files.is_empty() || !inputs.host_facilities.is_empty())
                    .then_some(ExtensionInputs {
                        version: 2,
                        files: &inputs.files,
                        host_facilities: &inputs.host_facilities,
                    }),
                environ: &definition.environ,
                watched_env: inputs.watched_env.as_ref(),
            },
            usize::MAX,
        )?; // No size cap (Bazel has none); allocation failure stays explicit.
        let provenance_digest = {
            use sha2::Digest as _;
            sha2::Sha256::digest(&provenance).into()
        };

        // Only an executing repository reads the bytes again (MEM2):
        // with a lockfile they are regenerated on demand from the
        // recipe (checked against the digest); without one they may
        // hold the evaluation's observations, so they are kept.
        let (provenance, recipe) = if lock.is_some() {
            let (host_os, host_arch) = host_factors.parts();
            let recipe = ProvenanceRecipe {
                public_label: group.label.to_string(),
                symbol: group.symbol.clone(),
                prefix: group.prefix.clone(),
                tag_classes: definition.tag_classes.clone(),
                source_guards,
                root_has_non_dev_dependency: group.root_has_non_dev_dependency,
                imports,
                host_os: host_os.map(str::to_owned),
                host_arch: host_arch.map(str::to_owned),
                environ: definition.environ.clone(),
            };
            (OnceLock::new(), Some(recipe))
        } else {
            let mut provenance = provenance;
            provenance.shrink_to_fit(); // the sink grows by doubling
            (OnceLock::from(provenance), None)
        };
        if let Some(speculated) = speculated {
            let Some(lock) = lock else {
                return Err(INELIGIBLE.to_owned());
            };
            let (entry, evaluated) = match (reused, evaluated_ahead, execution) {
                (Some(entry), _, _) => (entry, None),
                (
                    None,
                    Some((
                        entry,
                        specs,
                        (detail, network, start),
                        end,
                        generated_order,
                        explicit_attributes,
                    )),
                    Some(execution),
                ) => {
                    let factors = lock.factors.clone();
                    let evaluated = EvaluatedAhead {
                        lock,
                        execution,
                        specs,
                        generated_order,
                        explicit_attributes,
                        detail,
                        network: std::sync::Mutex::new(network),
                        printed: end > start,
                        failure: None,
                        loaded: None,
                    };
                    *speculated = Some(SpeculatedLock {
                        definition,
                        factors,
                        entry,
                        evaluated: Some(Arc::new(evaluated)),
                    });
                    return Ok(PreparedOrdinary {
                        loaded,
                        generated_mapping,
                        repositories,
                        provenance,
                        recipe,
                        spec_keys: std::sync::Mutex::new(BTreeMap::new()),
                        metadata,
                        import_error,
                        provenance_digest,
                    });
                }
                _ => return Err(INELIGIBLE.to_owned()),
            };
            *speculated = Some(SpeculatedLock {
                definition,
                factors: lock.factors,
                entry,
                evaluated,
            });
        }
        Ok(PreparedOrdinary {
            loaded,
            generated_mapping,
            repositories,
            provenance,
            recipe,
            spec_keys: std::sync::Mutex::new(BTreeMap::new()),
            metadata,
            import_error,
            provenance_digest,
        })
    }

    fn ordinary_repository(
        &self,
        canonical: &str,
    ) -> Result<(&PreparedOrdinary, &OrdinaryRepository), String> {
        let unknown = || {
            format!(
                "unknown canonical repository @@{canonical}; extension repository not materialized or module not selected"
            )
        };
        // Exact last-separator routing avoids executing an unrelated extension
        // for a merely similar canonical name. User names cannot contain '+'.
        let (prefix, name) = canonical.rsplit_once('+').ok_or_else(unknown)?;
        let runtime = self.direct_runtime()?;
        let id = runtime
            .catalog
            .ordinary_routes
            .get(prefix)
            .ok_or_else(unknown)?;
        crate::bzlmod::validate_repo_name(name).map_err(|error| error.to_string())?;
        let prepared = self.prepare_ordinary_group(id)?;
        let repository = prepared.repositories.get(name).ok_or_else(|| {
            format!("generated repository @@{canonical} was not declared by its module extension")
        })?;
        Ok((prepared, repository))
    }

    /// Step C worker probe for an ordinary (extension-generated)
    /// repository: only when the group is already prepared (its slot is
    /// ready — extension evaluation itself is coordinator-only) and the
    /// rule is not local.
    fn try_reuse_ordinary(&self, canonical: &str) -> Result<Option<PathBuf>, String> {
        // Before and after: a speculation that starts while this probe runs
        // may publish the tree it reads (crate::repository_speculation).
        if self.state.speculation.hides(canonical) {
            return Ok(self.published_after_speculation(canonical));
        }
        let reused = self.try_reuse_ordinary_unhidden(canonical)?;
        if reused.is_none() && waits_for_dependencies() {
            return Ok(self.published_after_requested_speculation(canonical));
        }
        Ok(reused.filter(|_| !self.state.speculation.hides(canonical)))
    }

    fn try_reuse_ordinary_unhidden(&self, canonical: &str) -> Result<Option<PathBuf>, String> {
        let Some((prefix, _name)) = canonical.rsplit_once('+') else {
            return Ok(None);
        };
        let runtime = self.direct_runtime()?;
        let Some(id) = runtime.catalog.ordinary_routes.get(prefix) else {
            return Ok(None);
        };
        let Some(prepared) = runtime
            .ordinary
            .get(id)
            .and_then(|s| s.ready())
            .map(|prepared| &**prepared)
            .or_else(|| self.adopt_speculated_group(id))
        else {
            return Ok(None);
        };
        let (_, repository) = self.ordinary_repository(canonical)?;
        if repository.definition.local {
            return Ok(None);
        }
        // Only the per-repo spec digest is cached (small strings,
        // review R1); framed provenance bytes are built on demand on
        // the execute path, never retained (perf follow-up 2).
        let spec_key = prepared.spec_key(self, repository)?;
        let workspace = crate::observed_fs::canonicalize(self.main_root())
            .map_err(|e| format!("cannot resolve workspace root: {e}"))?;
        let workspace_text = crate::repository_warm::workspace_text(&workspace);
        let validating = self.clone();
        let reused = crate::repository_store::try_reuse_in(
            self.source_cache_path()?,
            &repository.canonical_name,
            &spec_key,
            Some(&workspace_text),
            move |tree, recorded| {
                crate::repository_warm::unchanged(&validating, &workspace, tree, recorded)
            },
        )?;
        if let Some(root) = &reused {
            self.record_publication(
                canonical,
                crate::repository_publication::Origin::ExtensionV3,
                &spec_key,
                root,
            );
        }
        Ok(reused)
    }

    fn ordinary_root(&self, canonical: &str) -> Result<&Path, String> {
        let (prepared, repository) = self.ordinary_repository(canonical)?;
        let runtime = self.direct_runtime()?;
        repository
            .root
            .get_or_probe_obtaining(
                self.state.runtime_id,
                &format!("repository:{canonical}"),
                || UnitRoots::during(|| self.try_reuse_ordinary(canonical)),
                || {
                    if std::env::var_os("BAZEL_RS_DEBUG_PROVENANCE").is_some() {
                        eprintln!(
                            "PROVENANCE-ORDINARY {} {}",
                            repository.canonical_name,
                            String::from_utf8_lossy(prepared.provenance()?)
                        );
                    }
                    // Executed already by a speculation (parallel fetching,
                    // crate::repository_speculation): committed here, where
                    // the sequential engine executes the rule.
                    if (!repository.definition.local || self.eval_local_requested(canonical))
                        && let Some(outcome) = self.state.speculation.take(canonical)
                        && let Some(root) = self.commit_adopting(*outcome)
                    {
                        return Ok(root);
                    }
                    self.materialize_ordinary(prepared, repository)
                },
            )
            .inspect(|_| {
                self.note_root_obtained(runtime, canonical, &repository.root);
                self.retry_root_blocked();
            })
            .map(PathBuf::as_path)
    }

    /// Execute (or reuse) the extension-generated repository `repository`
    /// of the prepared group `prepared`: the evaluation of its root slot,
    /// on the coordinator or — non-local rules only — on a speculation
    /// worker ([`Self::speculation_job`]).
    fn materialize_ordinary(
        &self,
        prepared: &PreparedOrdinary,
        repository: &OrdinaryRepository,
    ) -> Result<PathBuf, String> {
        let (label, _) = repository
            .definition
            .identity
            .split_once('%')
            .ok_or_else(|| {
                format!(
                    "invalid repository rule identity {:?}",
                    repository.definition.identity
                )
            })?;
        let definition_label = Label::parse_canonical(label)?;
        // The spec digest is cached on the prepared group
        // (review R1); framed provenance bytes are built on
        // demand, unretained, on the execute path only
        // (materialize_lazy; perf follow-up 2 — no per-repo
        // ~31 MB cache).
        let spec_key = {
            let _m = crate::repository_store::timing::mark(
                &crate::repository_store::timing::PHASES.spec_serialize,
            );
            prepared.spec_key(self, repository)?
        };
        crate::repository_store::timing::count_spec(spec_key.len() as u64, 0);
        let workspace = crate::observed_fs::canonicalize(self.main_root())
            .map_err(|e| format!("cannot resolve workspace root: {e}"))?;
        let workspace_text = crate::repository_warm::workspace_text(&workspace);
        let this = Arc::new(self.clone());
        let validating = Arc::new(self.clone());
        // Local rules never reuse across invocations here either
        // (shouldUseCachedRepoContents; see the direct path).
        let local = repository.definition.local;
        let provenance = move || prepared.framed_provenance(repository);
        // A local execution's observations for its replay record.
        let observed = std::cell::RefCell::new(None);
        let observed_by = &observed;
        let definition_label_ref = &definition_label;
        let execute = move |stage: &Path| {
            let started = std::time::Instant::now();
            let pinning = if local { this.replay_scope() } else { None };
            let executed = crate::repository_ctx::execute(
                this.clone(),
                &repository.definition,
                &prepared.loaded.functions,
                &repository.attributes,
                &repository.canonical_name,
                &repository.original_name,
                definition_label_ref,
                stage,
            )?;
            drop(pinning);
            speculation_order_check()?;
            if local {
                *observed_by.borrow_mut() =
                    Some(LocalObservation::of(&executed, started.elapsed()));
            } else {
                taint_printed_output(&repository.canonical_name, &executed);
            }
            let inputs =
                crate::host_os::repository_inputs(this.host()?.as_ref(), &executed.inputs)?;
            let recorded =
                crate::repository_warm::record(&executed.inputs, &executed.watch_names, stage)?;
            let resolved = executed
                .resolved
                .iter()
                .filter_map(|name| {
                    this.root(name)
                        .ok()
                        .map(|root| (name.clone(), root.to_path_buf()))
                })
                .collect();
            Ok(crate::repository_store::Executed {
                inputs,
                recorded,
                resolved,
                reproducible: executed.reproducible,
            })
        };
        if local {
            let (root, execution) = crate::repository_store::materialize_local(
                self.source_cache_path()?,
                &repository.canonical_name,
                &spec_key,
                provenance,
                execute,
            )?;
            // A local rule executes on every run (PERF-REPO).
            crate::repository_store::timing::record_local_execution(&repository.canonical_name);
            self.record_local_execution(
                &repository.canonical_name,
                crate::repository_publication::Origin::ExtensionV3,
                &spec_key,
                &repository.original_name,
                || {
                    Ok(crate::snapshot::replay::DefinitionSource::Ordinary {
                        rule_id: crate::lockfile_extensions::repo_rule_id(
                            &repository.definition.identity,
                        )?,
                    })
                },
                &repository.definition,
                &definition_label,
                &repository.attributes,
                &root,
                execution,
                observed.into_inner(),
            );
            return Ok(root);
        }
        let eligible = crate::remote_repo_cache::skipped(
            &repository.definition.identity,
            &repository.attributes,
        )
        .is_none();
        crate::remote_repo_cache::with_policy(eligible, || {
            crate::repository_store::materialize_lazy_in(
                self.source_cache_path()?,
                &repository.canonical_name,
                &spec_key,
                Some(&workspace_text),
                provenance,
                move |tree, recorded| {
                    crate::repository_warm::unchanged(&validating, &workspace, tree, recorded)
                },
                execute,
            )
        })
        .map(|(root, _)| {
            self.record_publication(
                &repository.canonical_name,
                crate::repository_publication::Origin::ExtensionV3,
                &spec_key,
                &root,
            );
            root
        })
    }

    fn record_publication(
        &self,
        canonical: &str,
        origin: crate::repository_publication::Origin,
        spec: &str,
        root: &Path,
    ) {
        if crate::observed_fs::recording()
            && let Ok(cache) = self.source_cache_path()
            && let Some(receipt) =
                crate::repository_store::selection_receipt(cache, canonical, origin, spec, root)
        {
            crate::observed_fs::publication_selection(receipt);
        }
    }

    /// Select exactly the mapping parsing needs, without demanding an extension
    /// catalog for base aliases or a module graph for canonical/local labels.
    /// `None` is the local fast path (including the main repository's @// alias).
    fn mapping_for_label(
        &self,
        text: &str,
        repository: &str,
    ) -> Result<Option<&BTreeMap<String, String>>, String> {
        // Apparent aliases require the owning module's mapping. Only the main
        // repository has the empty alias: external @// is NOT self or main.
        let main_empty_alias = repository.is_empty() && text.starts_with("@//");
        if let Some(pinned) = self.pinned_tables() {
            if !text.starts_with('@') || text.starts_with("@@") || main_empty_alias {
                return Ok(None);
            }
            // The complete mapping resolves every visible apparent name to
            // what the base/import selection below resolves it to (it is
            // the base mapping plus the active non-isolated imports), and
            // fails like it for the others; isolated imports are pinned.
            let entry = pinned.mappings.get(repository).ok_or_else(|| {
                format!("the repository mapping of @@{repository} is {NOT_PINNED}")
            })?;
            let apparent = text[1..]
                .split_once("//")
                .map_or(&text[1..], |(name, _)| name);
            if entry.isolated.contains(apparent) {
                return Err("isolated module extensions unsupported".to_owned());
            }
            return Ok(Some(&entry.mapping));
        }
        if text.starts_with('@') && !text.starts_with("@@") && !main_empty_alias {
            let graph = self.resolve_graph()?;
            let owner = if repository.is_empty() {
                Some((&graph.root, &graph.root_mapping))
            } else {
                graph
                    .modules
                    .get(repository)
                    .map(|module| (&module.module, &module.mapping))
            };
            if let Some((module, base_mapping)) = owner {
                let apparent = text[1..]
                    .split_once("//")
                    .map_or(&text[1..], |(name, _)| name);
                if base_mapping.contains_key(apparent) {
                    self.pin_complete_mapping(repository);
                    return Ok(Some(base_mapping));
                }
                let imported_usage = module.extension_usages.iter().find(|usage| {
                    usage.imports.iter().any(|import| {
                        import.local_name == apparent
                            && !(import.dev_dependency
                                && (!repository.is_empty()
                                    || self.state.options.ignore_dev_dependencies))
                    })
                });
                // Selected-module base aliases remain independent of extension
                // catalog allocation. Only an active generated import needs it.
                if imported_usage.is_some_and(|usage| usage.identity.isolation.is_some()) {
                    return Err("isolated module extensions unsupported".to_owned());
                }
                let supported_generated_import = imported_usage.is_some();
                if !supported_generated_import {
                    self.pin_complete_mapping(repository);
                    return Ok(Some(base_mapping));
                }
            }
            self.mapping(repository).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Inside a replay scope, pin `repository`'s complete mapping when this
    /// parse used its module's base mapping (a pinned set parses through the
    /// complete one), if the catalog exists already (never built for this).
    fn pin_complete_mapping(&self, repository: &str) {
        if self.capturing().is_some() && matches!(self.state.direct.get(), Some(Ok(_))) {
            let _ = self.mapping(repository);
        }
    }

    pub(crate) fn resolution_size_bound(
        &self,
        text: &str,
        repository: &str,
        package: &str,
    ) -> Result<usize, String> {
        let empty = BTreeMap::new();
        let mapping = self.mapping_for_label(text, repository)?.unwrap_or(&empty);
        Ok(Label::resolution_size_bound(
            text, repository, package, mapping,
        ))
    }

    pub fn parse(&self, text: &str, repository: &str, package: &str) -> Result<Label, String> {
        if let Some(mapping) = self.mapping_for_label(text, repository)? {
            Label::parse_in(text, repository, package, mapping)
        } else {
            let mapping = if repository.is_empty() && text.starts_with("@//") {
                BTreeMap::from([(String::new(), String::new())])
            } else {
                BTreeMap::new()
            };
            Label::parse_in(text, repository, package, &mapping)
        }
    }

    /// Label.parseWithPackageContext (cmdline/Label.java:177-238): an
    /// apparent repository the context repository does not see is NOT an
    /// error but an unresolvable repository name
    /// (RepositoryMapping.get, cmdline/RepositoryMapping.java:133-140) with
    /// SpellChecker.didYouMean over the context repository's mapping keys;
    /// only a later fetch of that repository fails
    /// (crate::label::unresolvable_package_message). Every other error is
    /// returned unchanged.
    pub fn parse_deferred(
        &self,
        text: &str,
        repository: &str,
        package: &str,
    ) -> Result<Label, String> {
        match self.parse(text, repository, package) {
            Err(error) if error.starts_with("unknown apparent repository") => {
                let name = crate::bazel_label::Parts::parse(text)
                    .ok()
                    .and_then(|parts| parts.repo.filter(|_| !parts.repo_is_canonical))
                    .unwrap_or_default();
                let suggestion = self.unknown_repository_suggestion(name, repository);
                crate::label::deferred_label(text, repository, &suggestion).ok_or(error)
            }
            other => other,
        }
    }

    /// SpellChecker.didYouMean(name, mapping.entries().keySet()) for the
    /// context repository's complete mapping. Bazel iterates the mapping in
    /// insertion order and keeps the first of equally close candidates;
    /// native mappings are sorted maps, so a tie between equally distant
    /// names picks the lexicographically first (docs/EXTENSION_REPO_MAPPING.md).
    pub fn unknown_repository_suggestion(&self, name: &str, repository: &str) -> String {
        let keys = match self.mapping(repository) {
            Ok(mapping) => mapping.keys().map(String::as_str).collect::<Vec<_>>(),
            Err(_) => return String::new(),
        };
        crate::native_rules::did_you_mean(name, &keys)
    }
}

pub use crate::module_root_warm::Scope as RootWarmingScope;

/// [`registry_source_root`] ahead of the demand (crate::module_root_warm):
/// archive sources only, the registry files peeked (never recorded).
#[allow(clippy::too_many_arguments)]
///
/// `offline` (a speculative extension preparation's root,
/// `RepositorySet::speculative_registry_root`): never over the network —
/// the registry files the session read already or a local registry's, the
/// archive from the download or repository cache.
fn warm_registry_source_root(
    access: &crate::registry_session::SessionHandle,
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
    offline: bool,
) -> Option<PathBuf> {
    let peek = |relative: &str| {
        if offline {
            access.peek_object_offline(registry, relative)
        } else {
            access.peek_object(registry, relative)
        }
    };
    let source = peek(&format!("modules/{name}/{version}/source.json"))?;
    match source.get("type") {
        None => {}
        Some(serde_json::Value::String(kind)) if kind == "archive" => {}
        Some(_) => return None,
    }
    let config = peek("bazel_registry.json");
    crate::materializer::warm_with_registry_config(
        registry,
        name,
        version,
        module_file,
        &source,
        cache,
        local_patches,
        downloads_enabled && !offline,
        config,
    )
    .ok()
}

#[allow(clippy::too_many_arguments)]
fn registry_source_root(
    access: &crate::registry_session::SessionHandle,
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
) -> Result<PathBuf, String> {
    let relative = format!("modules/{name}/{version}/source.json");
    let descriptor = registry.location(&relative);
    let source = access
        .read_object(registry, &relative)?
        .ok_or_else(|| format!("missing registry source descriptor {descriptor}"))?;
    if access.publication_proof()
        && source
            .get("type")
            .is_none_or(|kind| kind.as_str() == Some("archive"))
    {
        return crate::materializer::probe_with_registry_config(
            registry,
            name,
            version,
            module_file,
            &source,
            cache,
            local_patches,
            access.read_object(registry, "bazel_registry.json")?,
        );
    }
    match source.get("type") {
        Some(serde_json::Value::String(kind)) if kind == "local_path" => {}
        None => {
            return crate::materializer::materialize_with_registry_config(
                registry,
                name,
                version,
                module_file,
                &source,
                cache,
                local_patches,
                downloads_enabled,
                access.read_object(registry, "bazel_registry.json")?,
            );
        }
        Some(serde_json::Value::String(kind)) if kind == "archive" => {
            return crate::materializer::materialize_with_registry_config(
                registry,
                name,
                version,
                module_file,
                &source,
                cache,
                local_patches,
                downloads_enabled,
                access.read_object(registry, "bazel_registry.json")?,
            );
        }
        Some(kind) => return Err(format!("unsupported source type {kind} in {descriptor}")),
    }
    if local_patches.has_transformations() {
        return Err(format!(
            "single_version_override patches and patch_cmds are unsupported for local_path source in {descriptor}; live source checkout is not modified"
        ));
    }
    for key in source.keys() {
        if !matches!(key.as_str(), "type" | "path") {
            return Err(format!(
                "unsupported local_path source field {key:?} in {descriptor}; patches and other source transformations are not implemented"
            ));
        }
    }
    let path = source
        .get("path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            format!("local_path source requires a nonempty string path in {descriptor}")
        })?;
    if path.is_empty() || path.contains('\0') {
        return Err(format!(
            "invalid local_path path in {descriptor}: must be nonempty and contain no NUL"
        ));
    }
    let path = PathBuf::from(path);
    let chosen = if path.is_absolute() {
        path
    } else {
        let config_path = registry.location("bazel_registry.json");
        let config = access.read_object(registry, "bazel_registry.json").map_err(|error| {
            format!("relative local_path source requires registry module_base_path: {error}")
        })?.ok_or_else(|| format!("relative local_path source requires registry module_base_path: missing {config_path}"))?;
        let base = config
            .get("module_base_path")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                format!(
                    "relative local_path source requires string module_base_path in {config_path}"
                )
            })?;
        if base.contains('\0') {
            return Err(format!(
                "invalid module_base_path in {config_path}: NUL is not allowed"
            ));
        }
        // IndexRegistry.getLocalPathRepoSpec resolves a relative base against
        // the selected registry, not the workspace or source descriptor folder.
        let base = PathBuf::from(base);
        if base.is_absolute() {
            base.join(path)
        } else if let Some(registry) = registry.local_path() {
            registry.join(base).join(path)
        } else {
            return Err(format!(
                "relative module_base_path is unsupported for remote registry {registry}; local_path sources require an absolute path or absolute module_base_path"
            ));
        }
    };
    let root = crate::observed_fs::canonicalize(&chosen).map_err(|error| {
        format!(
            "cannot resolve registry local_path source {}: {error}",
            chosen.display()
        )
    })?;
    if access.publication_proof() {
        let cache = crate::observed_fs::canonicalize(cache).unwrap_or_else(|_| cache.to_path_buf());
        if root.starts_with(&cache) {
            return Err("registry local_path requires an unproved derived root".into());
        }
    }
    if !crate::observed_fs::is_dir(&root) {
        return Err(format!(
            "registry local_path source is not a directory: {}",
            root.display()
        ));
    }
    Ok(root)
}

/// The lockfile view of one module extension evaluation
/// (SingleExtensionEvalFunction.java:144-213).
#[derive(Clone, Debug)]
struct ExtensionLock {
    mode: crate::lockfile::LockfileMode,
    /// GsonTypeAdapterUtil's ModuleExtensionId spelling (`//:ext.bzl%ext`).
    id: String,
    /// ModuleExtensionId.toString (`@@//:ext.bzl%ext`), used in messages.
    display_id: String,
    factors: String,
    bzl_transitive_digest: String,
    usages_digest: String,
    /// The facts passed to the extension: the workspace lockfile's when
    /// present (and of the current facts_version), else the hidden lockfile's.
    facts: Vec<(String, crate::lockfile::Json)>,
    /// The workspace lockfile's facts, for error mode (:271-282).
    workspace_facts: Vec<(String, crate::lockfile::Json)>,
    /// The hidden lockfile's facts of the current facts_version, if any.
    hidden_facts: Option<Vec<(String, crate::lockfile::Json)>>,
    facts_version: i64,
    /// The entry for these factors: the workspace lockfile's, else the hidden one's.
    locked: Option<crate::lockfile::Json>,
    /// RepoRecordedInput.EnvVar.wrap of module_extension(environ=...),
    /// sorted by name (ModuleExtensionContext.java:91-93).
    static_env: Vec<crate::lockfile_extensions::RecordedInput>,
}

impl ExtensionLock {
    /// Whether `other` is the same lockfile state (an evaluation ahead's
    /// commit: what the sequential engine's check would see).
    fn same(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.id == other.id
            && self.factors == other.factors
            && self.bzl_transitive_digest == other.bzl_transitive_digest
            && self.usages_digest == other.usages_digest
            && self.facts == other.facts
            && self.workspace_facts == other.workspace_facts
            && self.hidden_facts == other.hidden_facts
            && self.facts_version == other.facts_version
            && self.locked == other.locked
            && self.static_env == other.static_env
    }
}

impl RepositorySet {
    /// The lockfile state of `group` in this invocation; None without a
    /// lockfile (`--lockfile_mode=off` or no registry session).
    fn extension_lock(
        &self,
        group: &repository_catalog::OrdinaryGroup,
        definition: &crate::module_extension::ExtensionDefinition,
        loaded: &loading::LoadedDefinition,
        factors: String,
    ) -> Result<Option<ExtensionLock>, String> {
        use crate::lockfile_extensions as lx;
        let Some(session) = self.state.options.registry_session.session() else {
            return Ok(None);
        };
        let mode = session.mode();
        if mode == crate::lockfile::LockfileMode::Off {
            return Ok(None);
        }
        let id = format!("{}%{}", group.label, group.symbol);
        let display_id = format!("{}%{}", group.label.canonical_starlark(), group.symbol);
        let context = |error: String| format!("module extension {display_id}: {error}");
        let facts_version = i64::from(definition.facts_version);
        let workspace = session.lockfile();
        let hidden = session.hidden_lockfile();
        // Its entry and facts are consulted in every mode: the analysis
        // snapshot's record of the hidden lockfile covers them. A
        // speculative preparation's are consulted where it is committed
        // (crate::extension_speculation: the commit checks the lock again).
        if !crate::extension_speculation::active() {
            session.note_hidden_consulted(&id);
        }
        let lx::LockSelection {
            facts,
            workspace_facts,
            hidden_facts,
            locked,
        } = lx::lock_selection(workspace, hidden, &id, &factors, facts_version);
        let mut names: Vec<&String> = definition.environ.names().iter().collect();
        names.sort_by(|a, b| crate::lockfile::java_string_cmp(a, b));
        names.dedup();
        let mut static_env = Vec::new();
        for name in names {
            let value = self
                .environment()
                .lookup(name)
                .map_err(|error| context(error.to_string()))?;
            static_env.push(lx::RecordedInput::env(name, value));
        }
        let usages = lx::usages_value(group).map_err(context)?;
        Ok(Some(ExtensionLock {
            mode,
            bzl_transitive_digest: lx::bzl_transitive_digest(
                &group.label,
                &loaded.load_graph,
                &loaded.sources,
            )
            .map_err(context)?,
            usages_digest: lx::usages_digest(&usages),
            id,
            display_id,
            factors,
            facts,
            workspace_facts,
            hidden_facts,
            facts_version,
            locked,
            static_env,
        }))
    }

    /// SingleExtensionEvalFunction.tryGettingValueFromLockFile (:331-407):
    /// the locked entry if it is up to date. In error mode an outdated
    /// non-reproducible entry is Bazel's error with every detected reason.
    fn reusable_lock_entry(
        &self,
        lock: &ExtensionLock,
    ) -> Result<Option<crate::lockfile::Json>, String> {
        use crate::lockfile::Json;
        use crate::lockfile_extensions as lx;
        let Some(entry) = &lock.locked else {
            return Ok(None);
        };
        let all = lock.mode == crate::lockfile::LockfileMode::Error;
        let id = &lock.display_id;
        let mut diffs = Vec::new();
        let string = |name: &str| match lx::member(entry, name) {
            Some(Json::String(text)) => Some(text.as_str()),
            _ => None,
        };
        if string("bzlTransitiveDigest") != Some(lock.bzl_transitive_digest.as_str()) {
            diffs.push(format!(
                "the implementation of the extension '{id}' or one of its transitive .bzl files has changed"
            ));
        }
        if (all || diffs.is_empty()) && string("usagesDigest") != Some(lock.usages_digest.as_str())
        {
            diffs.push(format!("the usages of the extension '{id}' have changed"));
        }
        if all || diffs.is_empty() {
            let inputs = match lx::member(entry, "recordedInputs") {
                Some(Json::Array(inputs)) => inputs.clone(),
                _ => Vec::new(),
            };
            if let Some(reason) = lx::outdated_input(&inputs, &LockInputProbe(self)) {
                diffs.push(format!(
                    "an input to the extension '{id}' changed: {reason}"
                ));
            }
        }
        let reproducible = lx::entry_is_reproducible(entry);
        if (all || diffs.is_empty())
            && lx::facts_block_reuse(entry, &lock.facts, lock.hidden_facts.as_deref())
        {
            diffs.push(format!(
                "the facts recorded in the lockfile for the extension '{id}' do not match the result of its most recent evaluation"
            ));
        }
        if diffs.is_empty() {
            return Ok(Some(entry.clone()));
        }
        if all && !reproducible {
            return Err(lx::outdated_message(&diffs.join(",")));
        }
        Ok(None)
    }

    /// [`EvaluatedTaint::reprobe`]: whether the next command reuses `entry`
    /// (the evaluated result's lockfile entry as it parses it) as far as its
    /// recorded inputs decide — checked now through the recording facade,
    /// like [`Self::reusable_lock_entry`] — and binds from it exactly what
    /// the evaluation bound (`bound`); else why not.
    fn lock_entry_rebinds(
        &self,
        lock: &ExtensionLock,
        entry: &crate::lockfile::Json,
        bound: &ReprobedGroup<'_>,
    ) -> Result<(), String> {
        use crate::lockfile::Json;
        use crate::lockfile_extensions as lx;
        let string = |name: &str| match lx::member(entry, name) {
            Some(Json::String(text)) => Some(text.as_str()),
            _ => None,
        };
        if string("bzlTransitiveDigest") != Some(lock.bzl_transitive_digest.as_str())
            || string("usagesDigest") != Some(lock.usages_digest.as_str())
        {
            return Err("its entry's digests differ".into());
        }
        let inputs = match lx::member(entry, "recordedInputs") {
            Some(Json::Array(inputs)) => inputs.clone(),
            _ => Vec::new(),
        };
        if let Some(reason) = lx::outdated_input(&inputs, &LockInputProbe(self)) {
            return Err(format!("an input is outdated: {reason}"));
        }
        let metadata = lx::member(entry, "moduleExtensionMetadata")
            .map(lx::metadata_from_json)
            .transpose()?;
        // The facts are no part of an entry's metadata (the lockfile keeps
        // them apart; the facts check is the confirmation's,
        // crate::registry_session::RegistrySession::note_settled_extension).
        let evaluated =
            bound
                .metadata
                .map(|metadata| crate::extension_metadata::ExtensionMetadata {
                    has_facts: false,
                    facts: None,
                    ..metadata.clone()
                });
        if metadata != evaluated {
            return Err("its entry's metadata differs".into());
        }
        let (recorded, _functions) = self.repositories_from_lock_entry(entry)?;
        let group = bound.group;
        let mut order = Vec::new();
        let mut rebound = BTreeMap::new();
        for recorded in recorded {
            let explicit: Vec<String> = recorded
                .order
                .iter()
                .filter(|name| {
                    !lx::LEGACY_BUILTIN_ATTRIBUTES.contains(&name.as_str())
                        && !matches!(
                            recorded.attributes.get(name.as_str()),
                            None | Some(crate::extension_calls::RecordedValue::None)
                        )
                })
                .cloned()
                .collect();
            if bound.explicit_attributes.get(&recorded.name) != Some(&explicit) {
                return Err(format!("{}: its explicit attributes differ", recorded.name));
            }
            if !bound.generated_mapping.contains_key(&recorded.name) {
                return Err(format!("{}: not generated", recorded.name));
            }
            // Its own canonical name: the mapping may carry a root module
            // override_repo of this name instead.
            let canonical_name = &format!("{}+{}", group.prefix, recorded.name);
            let attributes = repository_rule::bind_recorded_attributes_where(
                &recorded.definition,
                &recorded.attributes,
                canonical_name,
                |text| {
                    Label::parse_in(
                        text,
                        &group.label.repository,
                        &group.label.package,
                        bound.generated_mapping,
                    )
                },
                &format!(
                    "in the extension '{}%{}'",
                    group.label.canonical_starlark(),
                    group.symbol
                ),
            )?;
            order.push(recorded.name.clone());
            rebound.insert(
                recorded.name.clone(),
                OrdinaryRepository {
                    definition: recorded.definition,
                    attributes,
                    explicit,
                    original_name: recorded.name,
                    canonical_name: canonical_name.clone(),
                    root: DemandSlot::new(),
                },
            );
        }
        if order != bound.generated_order {
            return Err("its repositories' order differs".into());
        }
        for (name, repository) in &rebound {
            let evaluated = bound
                .repositories
                .get(name)
                .ok_or_else(|| format!("{name}: not generated"))?;
            if repository_specification(repository)? != repository_specification(evaluated)? {
                return Err(format!("{name}: its specification differs"));
            }
        }
        if rebound.len() != bound.repositories.len() {
            return Err("its repositories differ".into());
        }
        Ok(())
    }

    /// The repository calls of a locked entry's generatedRepoSpecs: each
    /// RepoRuleId's rule loaded from its .bzl file (BzlmodRepoRuleCreator),
    /// attributes deserialized like AttributeValuesAdapter.read.
    fn repositories_from_lock_entry(
        &self,
        entry: &crate::lockfile::Json,
    ) -> Result<
        (
            Vec<crate::extension_calls::RecordedRepository>,
            Vec<starlark::values::OwnedFrozenValue>,
        ),
        String,
    > {
        use crate::extension_calls::{RecordedRepository, RecordedValue};
        use crate::lockfile::Json;
        use crate::lockfile_extensions as lx;
        let Some(Json::Object(specs)) = lx::member(entry, "generatedRepoSpecs") else {
            return Err("MODULE.bazel.lock entry without generatedRepoSpecs".to_owned());
        };
        let mut definitions: BTreeMap<String, repository_rule::RuleDefinition> = BTreeMap::new();
        let mut functions = Vec::new();
        let mut repositories = Vec::new();
        for (name, spec) in specs {
            let Some(Json::String(rule_id)) = lx::member(spec, "repoRuleId") else {
                return Err(format!(
                    "MODULE.bazel.lock repo spec {name:?} without a repoRuleId"
                ));
            };
            if !definitions.contains_key(rule_id) {
                let (label, rule) = lx::parse_repo_rule_id(rule_id)?;
                // A local rule's replay loads it the same way from pinned
                // roots and mappings (crate::snapshot::replay).
                let pinning = self.replay_scope();
                let loaded = loading::load_shared_definition_module_in(
                    Arc::new(self.clone()),
                    &label,
                    &rule,
                    false,
                )?;
                drop(pinning);
                let definition = repository_rule::unpack(&loaded.value)
                    .map_err(|error| format!("repoRuleId {rule_id}: {error}"))?;
                functions.extend(loaded.functions);
                definitions.insert(rule_id.clone(), definition);
            }
            let mut attributes = BTreeMap::new();
            let mut order = vec!["name".to_owned()];
            attributes.insert("name".to_owned(), RecordedValue::String(name.clone()));
            if let Some(Json::Object(members)) = lx::member(spec, "attributes") {
                for (attribute, value) in members {
                    attributes.insert(attribute.clone(), lx::recorded_value(value)?);
                    order.push(attribute.clone());
                }
            }
            repositories.push(RecordedRepository {
                definition: definitions[rule_id].clone(),
                attributes,
                name: name.clone(),
                order,
            });
        }
        Ok((repositories, functions))
    }

    /// After a SingleExtensionValue exists: Bazel's error-mode checks for an
    /// evaluated extension (:237-282) and the result BazelLockFileModule
    /// records (:117-136, LockFileModuleExtension.WithFactors). Returns the
    /// entry an evaluated extension's result records (None when reused, not
    /// written, or when the entry is invalid — the warning it printed).
    fn record_extension_lock(
        &self,
        lock: &ExtensionLock,
        reused: Option<&crate::lockfile::Json>,
        execution: Option<&crate::extension_ctx::ExtensionExecution>,
        loaded: &loading::LoadedDefinition,
        metadata: Option<&crate::extension_metadata::ExtensionMetadata>,
        specs: Vec<(String, crate::lockfile::Json)>,
    ) -> Result<Option<crate::lockfile::Json>, String> {
        if self.state.publication_proof {
            return if reused.is_some() && execution.is_none() {
                Ok(None)
            } else {
                Err("publication proof cannot record an evaluated extension".into())
            };
        }
        use crate::lockfile::{Json, LockfileMode};
        use crate::lockfile_extensions as lx;
        let session = self
            .state
            .options
            .registry_session
            .session()
            .ok_or("internal error: lockfile without a registry session")?;
        if let Some(entry) = reused {
            if lock.mode.writes() {
                session.record_extension_result(lx::ExtensionResult {
                    id: lock.id.clone(),
                    factors: lock.factors.clone(),
                    entry: entry.clone(),
                    facts: Json::Object(lock.facts.clone()),
                    facts_version: lock.facts_version,
                });
            }
            return Ok(None);
        }
        let execution = execution.ok_or("internal error: neither reused nor evaluated")?;
        let (recorded, invisible) = Self::extension_recorded_inputs(lock, execution, loaded);
        if !invisible.is_empty() {
            crate::note!(
                "WARNING: The module extension {} produced an invalid lockfile entry because it referenced {}. Please report this issue to its maintainers.",
                lock.display_id,
                invisible.join(", ")
            );
        }
        let reproducible = metadata.is_some_and(|metadata| metadata.reproducible);
        if lock.mode == LockfileMode::Error && !reproducible {
            return Err(format!(
                "The module extension '{}'{} does not exist in the lockfile",
                lock.display_id,
                if lock.factors == "general" {
                    String::new()
                } else {
                    format!(" for platform {}", lock.factors)
                }
            ));
        }
        let new_facts = Self::evaluated_facts(metadata)?;
        if lock.mode == LockfileMode::Error
            && Json::Object(new_facts.clone()) != Json::Object(lock.workspace_facts.clone())
        {
            return Err(lx::outdated_message(&format!(
                "the extension '{}' has changed its facts: {} != {}",
                lock.display_id,
                facts_repr(&new_facts)?,
                facts_repr(&lock.workspace_facts)?
            )));
        }
        if !lock.mode.writes() {
            return Ok(None);
        }
        if let Some(reason) = &execution.inputs.bazel_unsupported {
            return Err(format!(
                "module extension {}: cannot write its MODULE.bazel.lock entry: {reason} (use --lockfile_mode=off)",
                lock.display_id
            ));
        }
        let entry = lx::entry_json(
            &lock.bzl_transitive_digest,
            &lock.usages_digest,
            &recorded,
            specs,
            lx::metadata_json(metadata),
        );
        session.record_extension_result(lx::ExtensionResult {
            id: lock.id.clone(),
            factors: lock.factors.clone(),
            entry: entry.clone(),
            facts: Json::Object(new_facts),
            facts_version: lock.facts_version,
        });
        Ok((invisible.is_empty()).then_some(entry))
    }

    /// The lockfile entry [`Self::record_extension_lock`] records for the
    /// evaluation `execution`, without recording it — `None` when the
    /// record would print, fail or not write (an evaluation ahead of its
    /// sequential position is then not kept: cold-eval P4b).
    fn evaluated_lock_entry(
        &self,
        lock: &ExtensionLock,
        execution: &crate::extension_ctx::ExtensionExecution,
        loaded: &loading::LoadedDefinition,
        metadata: Option<&crate::extension_metadata::ExtensionMetadata>,
        specs: Vec<(String, crate::lockfile::Json)>,
    ) -> Option<crate::lockfile::Json> {
        use crate::lockfile_extensions as lx;
        if self.state.publication_proof
            || !lock.mode.writes()
            || execution.inputs.bazel_unsupported.is_some()
            || self.state.options.registry_session.session().is_none()
        {
            ahead_debug(|| {
                format!(
                    "{} not kept: unsupported input {:?}",
                    lock.display_id, execution.inputs.bazel_unsupported
                )
            });
            return None;
        }
        let (recorded, invisible) = Self::extension_recorded_inputs(lock, execution, loaded);
        if !invisible.is_empty() || Self::evaluated_facts(metadata).is_err() {
            ahead_debug(|| format!("{} not kept: invisible {invisible:?}", lock.display_id));
            return None;
        }
        Some(lx::entry_json(
            &lock.bzl_transitive_digest,
            &lock.usages_digest,
            &recorded,
            specs,
            lx::metadata_json(metadata),
        ))
    }

    /// The facts an evaluation returned (its metadata's), as lockfile
    /// members.
    fn evaluated_facts(
        metadata: Option<&crate::extension_metadata::ExtensionMetadata>,
    ) -> Result<Vec<(String, crate::lockfile::Json)>, String> {
        use crate::lockfile::Json;
        match metadata.and_then(|metadata| metadata.facts.as_deref()) {
            Some(text) => match crate::lockfile::parse_json(text) {
                Ok(Json::Object(members)) => Ok(members),
                _ => Err(format!("internal error: invalid facts encoding {text}")),
            },
            None => Ok(Vec::new()),
        }
    }

    /// An evaluation's recorded inputs for its lockfile entry, and the
    /// apparent names it referenced that no repository mapping saw.
    fn extension_recorded_inputs(
        lock: &ExtensionLock,
        execution: &crate::extension_ctx::ExtensionExecution,
        loaded: &loading::LoadedDefinition,
    ) -> (Vec<crate::lockfile_extensions::RecordedInput>, Vec<String>) {
        use crate::lockfile_extensions as lx;
        // The ModuleExtensionContext's recorded inputs: static environment,
        // static repository mappings (rows by repository name, columns by
        // apparent name; ImmutableTable in Label.SimpleRepoMappingRecorder,
        // cmdline/Label.java:266-281), then observations in order.
        let mut table: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
        for entry in loaded
            .repo_mappings
            .iter()
            .chain(&execution.tag_repo_mappings)
            // Lookups only bazel-rs records stay out of the lockfile.
            .filter(|entry| entry.lockfile)
        {
            table.insert(
                (entry.from.clone(), entry.apparent.clone()),
                entry.canonical.clone(),
            );
        }
        let mut static_mappings: Vec<_> = table.into_iter().collect();
        static_mappings.sort_by(|((a_from, a_name), _), ((b_from, b_name), _)| {
            crate::lockfile::java_string_cmp(a_from, b_from)
                .then_with(|| crate::lockfile::java_string_cmp(a_name, b_name))
        });
        let mut recorded = Vec::new();
        for input in &lock.static_env {
            lx::push_recorded(&mut recorded, input.clone());
        }
        for ((from, apparent), canonical) in static_mappings {
            lx::push_recorded(
                &mut recorded,
                lx::RecordedInput::repo_mapping(&from, &apparent, canonical),
            );
        }
        for input in &execution.inputs.bazel {
            lx::push_recorded(&mut recorded, input.clone());
        }
        // SingleExtensionEvalFunction.java:237-257.
        let invisible: Vec<String> = recorded
            .iter()
            .filter(|input| input.key.starts_with("REPO_MAPPING:") && input.value.is_none())
            .filter_map(|input| {
                lx::unescape(&input.key["REPO_MAPPING:".len()..])
                    .and_then(|key| key.split_once(',').map(|(_, name)| format!("@{name}")))
            })
            .collect();
        (recorded, invisible)
    }
}

/// Starlark.repr of a Facts value (SingleExtensionEvalFunction.java:275-280).
fn facts_repr(members: &[(String, crate::lockfile::Json)]) -> Result<String, String> {
    starlark::environment::Module::with_temp_heap(|module| {
        crate::extension_ctx::alloc_json(
            module.heap(),
            &crate::lockfile::Json::Object(members.to_vec()),
        )
        .map(|value| value.to_repr())
        .map_err(|error| error.to_string())
    })
}

/// The core of [`RepositorySet::friendly_repository`] over explicit roots:
/// the name of the longest root containing `path` — each root tried as
/// given and as `canonical` resolves it — and `path` relative to that root.
/// Equally long roots resolve to the smallest name.
fn longest_root(
    roots: impl IntoIterator<Item = (String, PathBuf)>,
    mut canonical: impl FnMut(&Path) -> Option<PathBuf>,
    path: &Path,
) -> Option<(String, PathBuf)> {
    let mut best: Option<(usize, String, PathBuf)> = None;
    for (name, root) in roots {
        let resolved = canonical(&root);
        for candidate in std::iter::once(root).chain(resolved) {
            let Ok(relative) = path.strip_prefix(&candidate) else {
                continue;
            };
            let length = candidate.as_os_str().len();
            if best.as_ref().is_none_or(|(longest, smallest, _)| {
                length > *longest || (length == *longest && name < *smallest)
            }) {
                best = Some((length, name.clone(), relative.to_path_buf()));
            }
        }
    }
    best.map(|(_, name, relative)| (name, relative))
}

/// Current values of recorded inputs (RepoRecordedInput.getValue).
struct LockInputProbe<'a>(&'a RepositorySet);

impl LockInputProbe<'_> {
    fn host_path(
        &self,
        path: &crate::lockfile_extensions::FriendlyPath,
    ) -> Result<PathBuf, String> {
        if self.0.state.publication_proof {
            let repository = path
                .repository
                .as_deref()
                .ok_or("absolute extension inputs are unsupported in publication proof")?;
            let root = crate::observed_fs::canonicalize(self.0.root(repository)?)
                .map_err(|e| e.to_string())?;
            if !crate::repository_warm::proof_path(
                &root,
                &path.path,
                repository.is_empty().then_some(self.0.source_cache_path()?),
            ) {
                return Err("publication proof requires an unsupported extension input".into());
            }
        }
        Ok(match path.repository.as_deref() {
            None => PathBuf::from(&path.path),
            Some("") => self.0.main_root().join(&path.path),
            Some(repository) => self.0.root(repository)?.join(&path.path),
        })
    }

    /// Why a workspace-relative (or absolute) key naming the repository
    /// store is outdated (review i20). Before keys were
    /// RepoCacheFriendlyPaths, with the cache inside the workspace (the
    /// default layout) a module extension's read of another repository's
    /// file was keyed as a path into that repository's content-addressed
    /// store tree through the workspace, `@@//bazel-rs-out/repositories/...`.
    /// Store trees are never rewritten, so such a key kept validating after
    /// the repository was fetched anew and the extension stayed stale.
    /// Re-evaluating once in update mode records `@@NAME//path` keys instead
    /// (error mode writes no lockfile: docs/REPOSITORY_RULES.md, upgrade
    /// note), and since `friendly_repository` never keys a store path to the
    /// workspace, a re-evaluation never records this kind again. With the
    /// cache outside the workspace the keys were already `@@NAME//path`, and
    /// no bazel-rs has written an absolute key into a lockfile (a path in no
    /// repository fails the write: `Context::record_bazel_file`), so the
    /// absolute branch is defensive, for keys written by hand or by another
    /// tool. Keys of a named repository resolve through its current root and
    /// are never affected.
    fn store_key(&self, path: &crate::lockfile_extensions::FriendlyPath) -> Option<String> {
        let host = match path.repository.as_deref() {
            None => PathBuf::from(&path.path),
            Some("") => self.0.main_root().join(&path.path),
            Some(_) => return None,
        };
        self.0.in_repository_store(&host).then(|| {
            format!(
                "{path} is a path into the native repository store (recorded by an older bazel-rs)"
            )
        })
    }
}

impl crate::lockfile_extensions::InputProbe for LockInputProbe<'_> {
    fn file(&self, path: &crate::lockfile_extensions::FriendlyPath) -> Result<String, String> {
        if let Some(reason) = self.store_key(path) {
            return Err(reason);
        }
        let host = self
            .host_path(path)
            .map_err(|error| format!("failed to stat {path}: {error}"))?;
        match crate::observed_fs::metadata(&host) {
            Ok(metadata) if metadata.is_dir() => Ok("DIR".to_owned()),
            Ok(metadata) if metadata.is_file() => {
                let bytes = crate::observed_fs::read(&host)
                    .map_err(|error| format!("failed to stat {path}: {error}"))?;
                Ok(
                    sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(&bytes))
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                )
            }
            Ok(_) => Err(format!(
                "failed to stat {path}: special files are not supported by the native profile"
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok("ENOENT".to_owned())
            }
            Err(error) => Err(format!("failed to stat {path}: {error}")),
        }
    }

    fn dirents(&self, path: &crate::lockfile_extensions::FriendlyPath) -> Result<String, String> {
        use std::os::unix::ffi::OsStrExt as _;
        if let Some(reason) = self.store_key(path) {
            return Err(reason);
        }
        let host = self.host_path(path)?;
        let names =
            crate::observed_fs::read_dir_projected(&host, &crate::observed_fs::Projection::All)
                .and_then(|entries| {
                    entries
                        .into_iter()
                        .map(|entry| entry.map(|entry| entry.file_name().as_bytes().to_vec()))
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|error| format!("failed to list {path}: {error}"))?;
        Ok(crate::lockfile_extensions::dirents_marker_value(&names))
    }

    fn env(&self, name: &str) -> Result<Option<String>, String> {
        self.0
            .environment()
            .lookup(name)
            .map_err(|error| error.to_string())
    }

    fn mapping(&self, from: &str, apparent: &str) -> Result<Option<String>, String> {
        Ok(self.0.mapping(from).ok().map(|mapping| {
            mapping
                .get(apparent)
                .cloned()
                .unwrap_or_else(|| apparent.to_owned())
        }))
    }
}

/// A module repository's materialization slot, honoring the no-demand
/// guard (crate::repository_demand): a thread that must not fetch sees the
/// [`crate::repository_demand::NEEDS_REPOSITORY`] sentinel instead of
/// running the initializer; a materialized repository is returned as
/// usual. The coordinator re-runs the aborted unit inline at its commit
/// slot, where fetching is allowed (review §1.2).
fn guarded_root_slot<'a>(
    slot: &'a std::sync::OnceLock<Result<PathBuf, String>>,
    repository: &str,
    init: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<&'a Path, String> {
    if let Some(result) = slot.get() {
        return result.as_ref().map(PathBuf::as_path).map_err(Clone::clone);
    }
    if crate::repository_demand::no_demand_active() {
        crate::repository_demand::note_sentinel_about(|| format!("root @@{repository}"));
        return Err(format!(
            "{}: repository @@{repository} is unfetched and this thread does not fetch",
            crate::repository_demand::NEEDS_REPOSITORY
        ));
    }
    slot.get_or_init(|| {
        let _span = crate::timeline::span("module-root", || repository.to_owned());
        init()
    })
    .as_ref()
    .map(PathBuf::as_path)
    .map_err(Clone::clone)
}

/// Registration patterns with the repository each is parsed in (module
/// order, `""` for the main repository).
pub(crate) type Registrations = Vec<(String, Vec<String>)>;

fn lock_ignoring_poison<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A resolution failure as the main repository mapping's
/// (RepositoryMappingFunction): `--check_direct_dependencies=error`'s
/// failure is reported as `Error computing the main repository mapping:
/// Direct dependency check failed.` by every command that computes the
/// mapping (B118; `mod` computes none and keeps the bare message); any
/// other error as it is.
pub fn main_repository_mapping_error(error: String) -> String {
    if error == module_graph::DIRECT_DEPS_CHECK_FAILED {
        format!("Error computing the main repository mapping: {error}")
    } else {
        error
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_budget_counts_serialized_bytes_and_rejects_before_growth() {
        let input = BTreeMap::from([("nul", "\0\0\0"), ("text", "plain")]);
        let expected = serde_json::to_vec(&input).unwrap();
        assert_eq!(
            bounded_provenance(&input, expected.len()).unwrap(),
            expected
        );
        assert!(
            bounded_provenance(&input, expected.len() - 1)
                .unwrap_err()
                .contains("host provenance limit")
        );
        assert!(
            bounded_provenance(&vec![255_u8; 4096], 4096)
                .unwrap_err()
                .contains("host provenance limit")
        );
        assert!(bounded_provenance(&(), 0).is_err());
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = crate::test_temp::root().join(format!(
                "bazel-rs-repository-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn registry(&self) -> RepositorySet {
            self.write(
                "main/MODULE.bazel",
                "module(name='main')\nbazel_dep(name='dep',version='1')\n",
            );
            self.write(
                "registry/modules/dep/1/MODULE.bazel",
                "module(name='dep',version='1')\n",
            );
            RepositorySet::with_options(
                self.0.join("main"),
                ResolverOptions {
                    registries: vec![self.0.join("registry").into()],
                    ..ResolverOptions::default()
                },
            )
        }

        fn source(&self, value: serde_json::Value) {
            self.write("registry/modules/dep/1/source.json", &value.to_string());
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // The registry trees in it are sealed (read-only directories).
            let _ = crate::repository_ctx::remove_tree(&self.0);
        }
    }

    fn assert_root_module_demand_is_lazy(repos: &RepositorySet) {
        assert!(repos.state.resolved.get().is_none());
        assert!(repos.state.direct.get().is_none());
        assert!(repos.state.registry_roots.get().is_none());
        assert!(repos.state.absolute_source_cache.get().is_none());
    }

    #[test]
    fn root_module_preflight_records_unused_declarations_without_demand() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='main')\nbazel_dep(name='not_downloaded',version='1')\nr=use_repo_rule('//:poison.bzl','r')\nr(name='direct')\ne=use_extension('//:poison.bzl','extension')\ne.tag(value='recorded')\nuse_repo(e,'ordinary')\n");
        f.write("poison.bzl", "fail('definition must not load')\n");
        f.write("BUILD", "fail('BUILD must not load')\n");
        let repos = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                registries: vec![f.0.join("absent-registry").into()],
                ..Default::default()
            },
        );
        repos.validate_root_module().unwrap();
        assert!(repos.state.root_module.get().unwrap().is_ok());
        assert_root_module_demand_is_lazy(&repos);
        assert!(!f.0.join("bazel-rs-out").exists());
        assert!(!f.0.join("absent-registry").exists());
    }

    #[test]
    fn root_module_success_shared_by_clones_preserves_graph_metadata_after_edit() {
        let f = Fixture::new();
        let repos = f.registry();
        f.write("main/MODULE.bazel", "module(name='before',version='1')\nbazel_dep(name='dep',version='1',repo_name='original')\n");
        repos.validate_root_module().unwrap();
        let cloned = repos.clone();
        f.write("main/MODULE.bazel", "module(name='after',version='2')\n");
        cloned.validate_root_module().unwrap();
        assert!(std::ptr::eq(
            repos.root_module().unwrap(),
            cloned.root_module().unwrap()
        ));
        assert_root_module_demand_is_lazy(&cloned);
        let graph = cloned.resolve_graph().unwrap();
        let info = graph.root.module.as_ref().unwrap();
        assert_eq!((&*info.name, &*info.version), ("before", "1"));
        assert_eq!(graph.root.dependencies.len(), 1);
        assert_eq!(graph.root_mapping["original"], "dep+");
        let ModuleSource::Registry {
            registry,
            module_file,
            ..
        } = &graph.modules["dep+"].source
        else {
            panic!("expected the original selected registry metadata");
        };
        assert_eq!(registry.local_path().unwrap(), f.0.join("registry"));
        assert_eq!(module_file, b"module(name='dep',version='1')\n");
        assert!(std::ptr::eq(graph, repos.resolve_graph().unwrap()));
        let fresh = RepositorySet::with_options(f.0.join("main"), repos.state.options.clone());
        fresh.validate_root_module().unwrap();
        let graph = fresh.resolve_graph().unwrap();
        assert_eq!(graph.root.module.as_ref().unwrap().name, "after");
        assert_eq!(graph.root.module.as_ref().unwrap().version, "2");
        assert!(graph.modules.is_empty());
    }

    #[test]
    fn root_module_language_errors_are_cached_across_clones_not_fresh_sets() {
        let f = Fixture::new();
        for source in [
            "x=RunEnvironmentInfo()",
            "x=UnknownRootSymbol",
            "module(",
            "x=1//0",
        ] {
            f.write("MODULE.bazel", source);
            let expected = crate::bzlmod::evaluate(&f.0.join("MODULE.bazel")).unwrap_err();
            let repos = RepositorySet::new(f.0.clone());
            let error = repos.validate_root_module().unwrap_err();
            assert_eq!(error, expected);
            assert!(error.contains("MODULE.bazel"), "{error}");
            assert_root_module_demand_is_lazy(&repos);
            let cloned = repos.clone();
            f.write("MODULE.bazel", "module(name='fixed')\n");
            assert_eq!(cloned.validate_root_module().unwrap_err(), error);
            assert_eq!(cloned.resolve_graph().unwrap_err(), error);
            let fresh = RepositorySet::new(f.0.clone());
            fresh.validate_root_module().unwrap();
            assert_eq!(
                fresh
                    .resolve_graph()
                    .unwrap()
                    .root
                    .module
                    .as_ref()
                    .unwrap()
                    .name,
                "fixed"
            );
        }
    }

    #[test]
    fn root_module_absence_is_valid_but_graph_demand_keeps_original_diagnostic() {
        let f = Fixture::new();
        let expected = crate::bzlmod::evaluate(&f.0.join("MODULE.bazel")).unwrap_err();
        let repos = RepositorySet::new(f.0.clone());
        repos.validate_root_module().unwrap();
        assert_root_module_demand_is_lazy(&repos);
        let cloned = repos.clone();
        f.write("MODULE.bazel", "module(name='created')\n");
        cloned.validate_root_module().unwrap();
        assert!(std::ptr::eq(
            repos.root_module().unwrap(),
            cloned.root_module().unwrap()
        ));
        assert_eq!(cloned.resolve_graph().unwrap_err(), expected);
        assert_eq!(repos.resolve_graph().unwrap_err(), expected);
        let fresh = RepositorySet::new(f.0.clone());
        fresh.validate_root_module().unwrap();
        assert_eq!(
            fresh
                .resolve_graph()
                .unwrap()
                .root
                .module
                .as_ref()
                .unwrap()
                .name,
            "created"
        );
    }

    #[test]
    fn root_module_source_cache_configuration_starts_a_fresh_runtime() {
        let f = Fixture::new();
        let repos = f.registry().with_source_cache("first".into());
        f.source(serde_json::json!({"type":"local_path", "path":f.0}));
        repos.validate_root_module().unwrap();
        repos.mapping("").unwrap();
        repos.root("dep+").unwrap();
        assert!(repos.state.root_module.get().is_some());
        assert!(repos.state.resolved.get().is_some());
        assert!(repos.state.direct.get().is_some());
        assert!(repos.state.registry_roots.get().is_some());
        assert!(repos.state.absolute_source_cache.get().is_some());
        f.write("main/MODULE.bazel", "module(name='fresh')\n");
        let fresh = repos.clone().with_source_cache("second".into());
        assert_ne!(fresh.state.runtime_id, repos.state.runtime_id);
        assert_eq!(fresh.state.options, repos.state.options);
        assert!(fresh.state.root_module.get().is_none());
        assert_root_module_demand_is_lazy(&fresh);
        fresh.validate_root_module().unwrap();
        assert_eq!(
            fresh
                .resolve_graph()
                .unwrap()
                .root
                .module
                .as_ref()
                .unwrap()
                .name,
            "fresh"
        );
        assert_eq!(
            repos
                .resolve_graph()
                .unwrap()
                .root
                .module
                .as_ref()
                .unwrap()
                .name,
            "main"
        );
        assert_eq!(fresh.source_cache_path().unwrap(), f.0.join("main/second"));
        assert_eq!(repos.source_cache_path().unwrap(), f.0.join("main/first"));
    }

    #[test]
    fn root_module_ignore_dev_context_is_recorded_and_configuration_is_isolated() {
        let f = Fixture::new();
        for source in [
            "r=use_repo_rule('//:absent.bzl','r')\nr(name='same')\nr(name='same',dev_dependency=True)\n",
            "local_path_override(module_name='unused',path='one')\nlocal_path_override(module_name='unused',path='two')\n",
        ] {
            f.write("MODULE.bazel", source);
            let strict = RepositorySet::new(f.0.clone());
            assert!(strict.validate_root_module().is_err());
            let ignored = RepositorySet::with_options(
                f.0.clone(),
                ResolverOptions {
                    ignore_dev_dependencies: true,
                    ..Default::default()
                },
            );
            ignored.validate_root_module().unwrap();
            assert_root_module_demand_is_lazy(&ignored);
            let expected = crate::bzlmod::evaluate_with_context(
                &f.0.join("MODULE.bazel"),
                crate::bzlmod::EvaluationContext {
                    role: crate::bzlmod::ModuleRole::Root,
                    ignore_dev_dependencies: true,
                    isolated_extension_usages: false,
                    print_is_noop: false,
                },
            )
            .unwrap();
            assert_eq!(ignored.resolve_graph().unwrap().root, expected);
            assert!(strict.clone().validate_root_module().is_err());
        }
    }

    #[test]
    fn root_module_builtin_profile_is_isolated_and_retained_by_source_cache_configuration() {
        // Both profiles reserve the built-in name (ModuleThreadContext.java:
        // 383-401); only the built-in profile records the implicit edge.
        let implicit = |repos: &RepositorySet| match repos.state.root_module.get() {
            Some(Ok(snapshot)) => snapshot.module_file().unwrap().implicit_dependencies.len(),
            other => panic!("{other:?}"),
        };
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='root')\n");
        let explicit = RepositorySet::new(f.0.clone());
        explicit.validate_root_module().unwrap();
        assert_eq!(implicit(&explicit), 0);
        let builtin = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                builtin_profile: module_graph::BuiltinProfile::Bazel93Builtins,
                ..Default::default()
            },
        );
        builtin.validate_root_module().unwrap();
        assert_eq!(implicit(&builtin), 1);
        f.write("MODULE.bazel", "module(name='bazel_tools')\n");
        builtin.clone().validate_root_module().unwrap();
        let fresh = builtin.with_source_cache("new-cache".into());
        assert_eq!(
            fresh.state.options.builtin_profile,
            module_graph::BuiltinProfile::Bazel93Builtins
        );
        assert!(fresh.state.root_module.get().is_none());
        let error = fresh.validate_root_module().unwrap_err();
        assert!(
            error.contains("already defined as the current module name"),
            "{error}"
        );
        assert_root_module_demand_is_lazy(&fresh);
        assert_eq!(
            RepositorySet::new(f.0.clone())
                .validate_root_module()
                .unwrap_err(),
            error
        );
        assert_eq!(implicit(&explicit), 0);
    }

    #[test]
    fn root_module_source_profile_error_remains_deferred_to_repository_demand() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='main')\nr=use_repo_rule('//:poison.bzl','r')\nr(name='made',text=str(len('é')))\n");
        f.write("poison.bzl", "fail('definition must not load')\n");
        let repos = RepositorySet::new(f.0.clone());
        repos.validate_root_module().unwrap();
        assert_root_module_demand_is_lazy(&repos);
        let error = repos
            .resolve_graph()
            .unwrap()
            .root
            .source_profile_error
            .as_ref()
            .unwrap()
            .clone();
        assert!(error.contains("non-ASCII"), "{error}");
        assert_eq!(
            repos.parse("@made//:file", "", "").unwrap().repository,
            "+r+made"
        );
        assert_eq!(repos.root("+r+made").unwrap_err(), error);
        assert!(!f.0.join("bazel-rs-out").exists());
    }

    #[test]
    fn root_module_invalid_registry_options_precede_recording() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "UnknownRootSymbol\n");
        let repos = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                registries: vec![Registry::parse("https://example.invalid").unwrap()],
                ..Default::default()
            },
        );
        let expected = repos.state.options.validate_registries().unwrap_err();
        assert_eq!(repos.validate_root_module().unwrap_err(), expected);
        assert!(repos.state.root_module.get().is_none());
        assert_root_module_demand_is_lazy(&repos);
        assert_eq!(repos.resolve_graph().unwrap_err(), expected);
        assert!(repos.state.root_module.get().is_none());
    }

    #[test]
    fn ordinary_repository_local_metadata_participates_in_provenance_not_attributes() {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            "e=use_extension('//:extension.bzl','extension')\nuse_repo(e,'implicit','explicit','enabled')\n",
        );
        f.write("BUILD", "fail('BUILD must not run')\n");
        f.write(
            "rules.bzl",
            "def implementation(ctx):\n    fail('repository callback must not run during preparation')\nImplementationAlias = implementation\nimplicit = repository_rule(ImplementationAlias)\nexplicit = repository_rule(ImplementationAlias, local=False)\nenabled = repository_rule(ImplementationAlias, local=True)\nAlias = enabled\n",
        );
        f.write(
            "reexport.bzl",
            "load(':rules.bzl', 'implicit', 'explicit', 'Alias')\nImplicit = implicit\nExplicit = explicit\nEnabled = Alias\n",
        );
        f.write(
            "extension.bzl",
            "load(':reexport.bzl', 'Implicit', 'Explicit', 'Enabled')\ndef implementation(ctx):\n    Implicit(name='implicit')\n    Explicit(name='explicit')\n    Enabled(name='enabled')\nextension = module_extension(implementation)\n",
        );
        let repos = RepositorySet::new(f.0.clone());
        let (prepared, enabled) = repos.ordinary_repository("+extension+enabled").unwrap();
        let provenance: serde_json::Value =
            serde_json::from_slice(prepared.provenance().unwrap()).unwrap();
        for (name, local) in [("implicit", false), ("explicit", false), ("enabled", true)] {
            let repository = &prepared.repositories[name];
            assert_eq!(repository.definition.local, local);
            assert_eq!(
                repository.definition.identity,
                format!("//:rules.bzl%{name}")
            );
            assert!(!repository.attributes.contains_key("local"));
            assert!(repository.definition.schema.is_empty());
            let specification: serde_json::Value =
                serde_json::from_slice(&repository_specification(repository).unwrap()).unwrap();
            assert_eq!(specification["local"], local);
            // configure=False (default) is omitted, keeping legacy bytes/keys.
            assert!(specification.get("configure").is_none());
            // v2: the group's provenance holds no repository.
            assert!(provenance.get("repositories").is_none());
        }
        let mut configured = OrdinaryRepository {
            definition: enabled.definition.clone(),
            attributes: enabled.attributes.clone(),
            explicit: enabled.explicit.clone(),
            original_name: enabled.original_name.clone(),
            canonical_name: enabled.canonical_name.clone(),
            root: DemandSlot::new(),
        };
        let unconfigured = serde_json::to_string(&configured).unwrap();
        configured.definition.configure = true;
        let with_configure: serde_json::Value = serde_json::to_value(&configured).unwrap();
        assert_eq!(with_configure["configure"], serde_json::Value::Bool(true));
        assert_ne!(serde_json::to_string(&configured).unwrap(), unconfigured);
        // Hold all source, identity, schema and call metadata constant: only the
        // retained local flag changes serialized provenance, including false.
        let mut toggled = OrdinaryRepository {
            definition: enabled.definition.clone(),
            attributes: enabled.attributes.clone(),
            explicit: enabled.explicit.clone(),
            original_name: enabled.original_name.clone(),
            canonical_name: enabled.canonical_name.clone(),
            root: DemandSlot::new(),
        };
        let before = bounded_provenance(&toggled, 4096).unwrap();
        toggled.definition.local = false;
        let after = bounded_provenance(&toggled, 4096).unwrap();
        assert_ne!(before, after);
        let mut before: serde_json::Value = serde_json::from_slice(&before).unwrap();
        let mut after: serde_json::Value = serde_json::from_slice(&after).unwrap();
        assert_eq!(
            before.as_object_mut().unwrap().remove("local"),
            Some(true.into())
        );
        assert_eq!(
            after.as_object_mut().unwrap().remove("local"),
            Some(false.into())
        );
        assert_eq!(before, after);
        assert!(!f.0.join("bazel-rs-out").exists());
    }

    #[test]
    fn download_policy_is_immutable_and_preserved_by_every_rebuilding_builder() {
        use crate::repository_environment::tests::Reader;
        let f = Fixture::new();
        let original = f.registry();
        assert!(original.repository_downloads_enabled());
        original.validate_root_module().unwrap();
        original.mapping("").unwrap();
        let disabled = original.clone().with_repository_downloads_enabled(false);
        assert!(original.repository_downloads_enabled());
        assert!(!disabled.clone().repository_downloads_enabled());
        assert!(Arc::ptr_eq(&disabled.state, &disabled.clone().state));
        let reader = Reader::new(Ok(None));
        for rebuilt in [
            disabled.clone(),
            disabled.clone().with_source_cache("other-cache".into()),
            disabled.clone().with_environment_reader(reader.clone()),
            disabled.clone().with_host(Err("test host".into())),
        ] {
            assert!(!rebuilt.repository_downloads_enabled());
            assert_ne!(original.state.runtime_id, rebuilt.state.runtime_id);
            assert_eq!(original.state.options, rebuilt.state.options);
            assert!(rebuilt.state.root_module.get().is_none());
            assert!(rebuilt.state.resolved.get().is_none());
            assert!(rebuilt.state.registry_roots.get().is_none());
            assert!(rebuilt.state.direct.get().is_none());
            assert!(rebuilt.state.absolute_source_cache.get().is_none());
        }
        assert!(Arc::ptr_eq(
            &original.state.environment,
            &disabled.state.environment
        ));
        assert!(Arc::ptr_eq(&original.state.host, &disabled.state.host));
        let enabled = disabled.with_repository_downloads_enabled(true);
        assert!(enabled.repository_downloads_enabled());
        assert_ne!(original.state.runtime_id, enabled.state.runtime_id);
        assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn changing_download_policy_does_not_reuse_demand_success_or_failure() {
        for failure in [false, true] {
            let f = environment_fixture(
                false,
                "[]",
                if failure {
                    "fail('old demand failure')"
                } else {
                    "ctx.file('value', 'old')"
                },
            );
            let original = RepositorySet::new(f.0.clone());
            let canonical = original.parse("@repo//:value", "", "").unwrap().repository;
            let old = original.root(&canonical).map(Path::to_owned);
            assert_eq!(old.is_err(), failure);
            let replacement = "def implementation(ctx):\n    ctx.file('value', 'new')\nR = repository_rule(implementation, environ=[])\n";
            f.write("rules.bzl", replacement);
            let fresh = original.clone().with_repository_downloads_enabled(false);
            assert_ne!(fresh.state.runtime_id, original.state.runtime_id);
            assert!(fresh.state.direct.get().is_none());
            let root = fresh.root(&canonical).unwrap();
            assert_eq!(std::fs::read(root.join("value")).unwrap(), b"new");
            assert_eq!(original.clone().root(&canonical).map(Path::to_owned), old);
            if let Ok(old) = old {
                assert_eq!(std::fs::read(old.join("value")).unwrap(), b"old");
            }
        }
    }

    #[test]
    fn download_policy_leaves_no_source_io_provenance_and_persistent_keys_unchanged() {
        for ordinary in [false, true] {
            let f = environment_fixture(ordinary, "[]", "ctx.file('value', 'constant')");
            let original = RepositorySet::new(f.0.clone());
            let canonical = original.parse("@repo//:value", "", "").unwrap().repository;
            let disabled = original.clone().with_repository_downloads_enabled(false);
            if ordinary {
                let before = original
                    .ordinary_repository(&canonical)
                    .unwrap()
                    .0
                    .provenance()
                    .unwrap();
                let after = disabled
                    .ordinary_repository(&canonical)
                    .unwrap()
                    .0
                    .provenance()
                    .unwrap();
                assert_eq!(before, after);
            }
            let root = original.root(&canonical).unwrap();
            assert_eq!(root, disabled.root(&canonical).unwrap());
            assert_eq!(std::fs::read(root.join("value")).unwrap(), b"constant");
        }
    }

    #[test]
    fn extension_io_zero_operations_omit_entire_field_and_preserve_legacy_key_order() {
        let f = environment_fixture(true, "[]", "ctx.file('value', 'constant')");
        let mut baseline = None;
        for enabled in [true, false] {
            let repos = RepositorySet::new(f.0.clone()).with_repository_downloads_enabled(enabled);
            let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
            let (prepared, _) = repos.ordinary_repository(&canonical).unwrap();
            let value: serde_json::Value =
                serde_json::from_slice(prepared.provenance().unwrap()).unwrap();
            let keys: Vec<_> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                [
                    "profile",
                    "public_label",
                    "symbol",
                    "prefix",
                    "sources",
                    "tag_classes",
                    "modules",
                    "source_guards",
                    "root_has_non_dev_dependency"
                ]
            );
            assert_eq!(value["profile"], "ordinary-file-template-v3");
            assert!(
                !String::from_utf8_lossy(prepared.provenance().unwrap()).contains("extension_io")
            );
            let root = repos.root(&canonical).unwrap().to_owned();
            let snapshot = (prepared.provenance().unwrap().to_vec(), root);
            if let Some(baseline) = &baseline {
                assert_eq!(&snapshot, baseline);
            } else {
                baseline = Some(snapshot);
            }
        }
    }

    #[test]
    fn module_downloads_are_host_facilities_not_content_inputs_and_rerun_per_runtime() {
        use crate::extension_io::tests::{Server, response};
        let a = vec![b'a'; 33000];
        let b = vec![b'b'; 33000];
        let server = Server::new(
            [&a, &a, &b, &b, &a, &a]
                .into_iter()
                .map(|bytes| response(200, bytes, ""))
                .collect(),
        );
        let f = environment_fixture(true, "[]", "ctx.file('value', 'constant')");
        f.write("extension.bzl", &format!("load(':rules.bzl', 'R')\ndef implementation(ctx):\n    ctx.download({url:?}, 'same', {sha:?}, allow_fail=True)\n    ctx.read('same', watch='no')\n    ctx.download({url:?}, 'same', {sha:?}, allow_fail=True)\n    R(name='repo')\n    R(name='other')\nextension=module_extension(implementation)\n", url=server.url, sha="00".repeat(32)));
        let mut roots = Vec::new();
        for index in 0..3 {
            let repos = RepositorySet::new(f.0.clone());
            let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
            let root = repos.root(&canonical).unwrap().to_owned();
            assert_eq!(std::fs::read(root.join("value")).unwrap(), b"constant");
            // Every fresh runtime re-evaluates the extension (two downloads),
            // memoized within the runtime.
            assert_eq!(server.count(), (index + 1) * 2);
            assert_eq!(repos.root(&canonical).unwrap(), root);
            let other = repos.parse("@other//:value", "", "").unwrap().repository;
            repos.root(&other).unwrap();
            assert_eq!(server.count(), (index + 1) * 2);
            let prepared = &repos.ordinary_repository(&canonical).unwrap().0;
            let value: serde_json::Value =
                serde_json::from_slice(prepared.provenance().unwrap()).unwrap();
            // Bazel records no input for a download or a read of the working
            // directory (StarlarkBaseExternalContext.java:1656-1676); the
            // non-hermetic facility is noted without URLs or content.
            assert_eq!(
                value["extension_inputs"],
                serde_json::json!({"version": 2, "host_facilities": ["download"]})
            );
            let receipt = serde_json::to_string(&value).unwrap();
            assert!(!receipt.contains(&server.url));
            assert!(!receipt.contains("modextwd"));
            roots.push(root);
        }
        // Identical generated repositories publish identically.
        assert_eq!(roots[0], roots[1]);
        assert_eq!(roots[0], roots[2]);
    }

    #[test]
    fn environment_snapshot_lifetime_follows_owner_not_source_cache_configuration() {
        use crate::repository_environment::{Watch, tests::Reader};
        let f = Fixture::new();
        let reader = Reader::new(Ok(Some("SyntheticSecret".into())));
        let original = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
        let clone = original.clone();
        let configured = clone.clone().with_source_cache("another-cache".into());
        assert!(Arc::ptr_eq(
            &original.state.environment,
            &clone.state.environment
        ));
        assert!(Arc::ptr_eq(
            &original.state.environment,
            &configured.state.environment
        ));
        assert_ne!(original.state.runtime_id, configured.state.runtime_id);
        for owner in [&original, &clone, &configured] {
            Watch::default()
                .observe(owner.environment(), "SYNTHETIC")
                .unwrap();
        }
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
        let fresh = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
        Watch::default()
            .observe(fresh.environment(), "SYNTHETIC")
            .unwrap();
        assert_eq!(reader.calls.load(Ordering::SeqCst), 2);
        assert!(!Arc::ptr_eq(
            &original.state.environment,
            &RepositorySet::new(f.0.clone()).state.environment
        ));
        assert!(!Arc::ptr_eq(
            &original.state.environment,
            &RepositorySet::with_options(f.0.clone(), ResolverOptions::default())
                .state
                .environment
        ));
        assert!(!format!("{original:?}").contains("SyntheticSecret"));
    }

    #[test]
    fn host_snapshot_is_shared_but_test_injection_starts_fresh_demand_state() {
        use crate::host_os::HostMetadata;
        use crate::repository_environment::tests::Reader;
        let f = environment_fixture(true, "[]", "ctx.file('value', 'constant')");
        let reader = Reader::new(Ok(Some("SyntheticSecret".into())));
        let original = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
        let canonical = original.parse("@repo//:value", "", "").unwrap().repository;
        let (prepared, _) = original.ordinary_repository(&canonical).unwrap();
        let bytes = prepared.provenance().unwrap().to_vec();
        let configured = original.clone().with_source_cache("another-cache".into());
        let replacement_reader = original.clone().with_environment_reader(reader.clone());
        for owner in [original.clone(), configured, replacement_reader] {
            assert!(Arc::ptr_eq(&original.state.host, &owner.state.host));
            assert!(Arc::ptr_eq(
                &original.host().unwrap(),
                &owner.host().unwrap()
            ));
        }
        let injected = original.clone().with_host(Ok(HostMetadata::fixture(
            "native-only",
            "test-arch",
            "test-os",
        )));
        assert!(!Arc::ptr_eq(&original.state.host, &injected.state.host));
        assert!(Arc::ptr_eq(
            &original.state.environment,
            &injected.state.environment
        ));
        assert!(injected.state.direct.get().is_none());
        assert!(injected.state.root_module.get().is_none());
        assert_ne!(original.state.runtime_id, injected.state.runtime_id);
        assert_eq!(
            original
                .ordinary_repository(&canonical)
                .unwrap()
                .0
                .provenance()
                .unwrap(),
            bytes
        );
        assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn native_only_host_factor_matrix_is_checked_before_materialization() {
        use crate::host_os::HostMetadata;
        use crate::repository_environment::tests::Reader;
        for os in [false, true] {
            for arch in [false, true] {
                let f = environment_fixture(true, "[]", "fail('repository callback must not run')");
                f.write("extension.bzl", &format!("load(':rules.bzl', 'R')\ndef implementation(ctx):\n    R(name='repo')\n    R(name='other')\nextension=module_extension(implementation, os_dependent={}, arch_dependent={})\n", if os { "True" } else { "False" }, if arch { "True" } else { "False" }));
                let reader = Reader::new(Ok(Some("SyntheticSecret".into())));
                let run = |name, host_arch, factor| {
                    let repos = RepositorySet::new(f.0.clone())
                        .with_environment_reader(reader.clone())
                        .with_host(Ok(HostMetadata::fixture(name, host_arch, factor)));
                    let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                    let (prepared, _) = repos.ordinary_repository(&canonical).unwrap();
                    assert!(!f.0.join("bazel-rs-out").exists());
                    prepared.provenance().unwrap().to_vec()
                };
                let base = run("getter", "arch-a", "os-a");
                assert_eq!(base != run("getter", "arch-a", "os-b"), os);
                assert_eq!(base != run("getter", "arch-b", "os-a"), arch);
                assert_eq!(base != run("getter", "arch-b", "os-b"), os || arch);
                assert_eq!(base, run("another getter", "arch-a", "os-a"));
                let json: serde_json::Value = serde_json::from_slice(&base).unwrap();
                if !os && !arch {
                    assert_eq!(json.as_object().unwrap().len(), 9);
                    assert!(json.get("host_factors").is_none());
                } else {
                    let factors = json["host_factors"].as_object().unwrap();
                    assert_eq!(factors.len(), usize::from(os) + usize::from(arch));
                    assert_eq!(
                        factors.get("os").and_then(|v| v.as_str()),
                        os.then_some("os-a")
                    );
                    assert_eq!(
                        factors.get("arch").and_then(|v| v.as_str()),
                        arch.then_some("arch-a")
                    );
                }
                assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[test]
    fn native_only_unread_host_rekeys_direct_and_generated_repositories_and_restores() {
        use crate::host_os::HostMetadata;
        use crate::repository_environment::tests::Reader;
        for ordinary in [false, true] {
            let f = environment_fixture(ordinary, "[]", "ctx.file('value', 'constant')");
            let reader = Reader::new(Ok(Some("SyntheticSecret".into())));
            let run = |name, arch, factor| {
                let repos = RepositorySet::new(f.0.clone())
                    .with_environment_reader(reader.clone())
                    .with_host(Ok(HostMetadata::fixture(name, arch, factor)));
                let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                let root = repos.root(&canonical).unwrap().to_owned();
                assert_eq!(std::fs::read(root.join("value")).unwrap(), b"constant");
                assert_eq!(repos.clone().root(&canonical).unwrap(), root);
                root
            };
            let base = run("getter-a", "arch-a", "os-a");
            assert_ne!(base, run("getter-b", "arch-a", "os-a"));
            assert_ne!(base, run("getter-a", "arch-b", "os-a"));
            // Canonical factor is not an unconditional repository host input.
            assert_eq!(base, run("getter-a", "arch-a", "os-b"));
            assert_eq!(base, run("getter-a", "arch-a", "os-a"));
            assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn host_getter_reads_never_enable_flags_but_selected_attributes_remain_inputs() {
        use crate::host_os::HostMetadata;
        for select in [false, true] {
            let f = Fixture::new();
            f.write("BUILD", "");
            f.write(
                "MODULE.bazel",
                "e=use_extension('//:extension.bzl','extension')\nuse_repo(e,'repo')\n",
            );
            f.write("rules.bzl", "def implementation(ctx):\n    fail('must not materialize')\nR=repository_rule(implementation, attrs={'selected':attr.string()})\n");
            f.write("extension.bzl", &format!("load(':rules.bzl','R')\ndef implementation(ctx):\n    host = ctx.os\n    name = host.name\n    arch = host.arch\n    R(name='repo', selected={})\nextension=module_extension(implementation)\n", if select { "name + '/' + arch" } else { "'constant'" }));
            let run =
                |name, arch| {
                    let repos = RepositorySet::new(f.0.clone())
                        .with_host(Ok(HostMetadata::fixture(name, arch, "canonical")));
                    let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                    let (prepared, repository) = repos.ordinary_repository(&canonical).unwrap();
                    let json: serde_json::Value =
                        serde_json::from_slice(prepared.provenance().unwrap()).unwrap();
                    assert!(json.get("host_factors").is_none());
                    assert!(!repository.attributes.contains_key("host_factors"));
                    assert!(!f.0.join("bazel-rs-out").exists());
                    prepared.framed_provenance(repository).unwrap()
                };
            let base = run("getter-a", "arch-a");
            assert_eq!(base != run("getter-b", "arch-a"), select);
            assert_eq!(base != run("getter-a", "arch-b"), select);
        }
    }

    #[test]
    fn unsupported_host_stays_lazy_then_fails_before_callbacks_and_publication() {
        use crate::repository_environment::tests::Reader;
        for ordinary in [false, true] {
            let f = environment_fixture(ordinary, "['SYNTHETIC']", "fail('callback ran')");
            let reader = Reader::new(Ok(Some("SyntheticSecret".into())));
            let repos = RepositorySet::new(f.0.clone())
                .with_environment_reader(reader.clone())
                .with_host(Err("synthetic unsupported host".into()));
            repos.validate_root_module().unwrap();
            let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
            for _ in 0..2 {
                let error = repos.root(&canonical).unwrap_err();
                assert!(error.contains("synthetic unsupported host"), "{error}");
                assert!(!error.contains("callback ran"));
            }
            assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
            let trees = f.0.join("bazel-rs-out/repositories/direct/trees");
            assert!(!trees.exists() || std::fs::read_dir(trees).unwrap().next().is_none());
        }
    }

    /// [`longest_root`] over literal roots, `canonical` mapping some of them.
    fn longest(
        roots: &[(&str, &str)],
        canonical: &[(&str, &str)],
        path: &str,
    ) -> Option<(String, String)> {
        let canonical: BTreeMap<PathBuf, PathBuf> = canonical
            .iter()
            .map(|(root, resolved)| (PathBuf::from(root), PathBuf::from(resolved)))
            .collect();
        longest_root(
            roots
                .iter()
                .map(|(name, root)| ((*name).to_owned(), PathBuf::from(root))),
            |root| canonical.get(root).cloned(),
            Path::new(path),
        )
        .map(|(name, relative)| (name, relative.to_str().unwrap().to_owned()))
    }

    /// Review i20: RepoCacheFriendlyPath's repository is the longest root
    /// containing the path. Nested roots name the innermost repository;
    /// equally long roots (repositories sharing one content-addressed tree)
    /// the smallest name in any order; a root matches as given or resolved,
    /// the longer candidate winning; prefixes match whole components.
    #[test]
    fn longest_root_takes_nested_roots_ties_and_canonical_roots() {
        let some = |name: &str, relative: &str| Some((name.to_owned(), relative.to_owned()));
        let nested = [
            ("", "/ws"),
            ("outer+", "/ws/vendor/outer"),
            ("inner+", "/ws/vendor/outer/inner"),
        ];
        let mut reversed = nested;
        reversed.reverse();
        for roots in [nested, reversed] {
            let at = |path| longest(&roots, &[], path);
            assert_eq!(
                at("/ws/vendor/outer/inner/x/y.txt"),
                some("inner+", "x/y.txt")
            );
            assert_eq!(at("/ws/vendor/outer/z.txt"), some("outer+", "z.txt"));
            assert_eq!(at("/ws/vendor/outer"), some("outer+", ""));
            assert_eq!(
                at("/ws/vendor/outer-sibling/z.txt"),
                some("", "vendor/outer-sibling/z.txt")
            );
            assert_eq!(at("/elsewhere/x"), None);
        }
        // Ties: one tree, three repositories.
        let tied = [
            ("b", "/store/tree"),
            ("a", "/store/tree"),
            ("c", "/store/tree"),
        ];
        let mut reversed = tied;
        reversed.reverse();
        for roots in [tied, reversed] {
            assert_eq!(longest(&roots, &[], "/store/tree/f"), some("a", "f"));
        }
        // Canonical: a root given through a symlink matches both spellings.
        let linked = [("", "/ws"), ("linked+", "/ws/link")];
        let resolved = [("/ws/link", "/real/dir")];
        assert_eq!(
            longest(&linked, &resolved, "/real/dir/f"),
            some("linked+", "f")
        );
        assert_eq!(
            longest(&linked, &resolved, "/ws/link/f"),
            some("linked+", "f")
        );
        assert_eq!(longest(&linked, &[], "/real/dir/f"), None);
        // The longer candidate wins: a short root resolving inside a longer
        // one, and a tie between one root's canonical form and another root.
        let roots = [("short", "/l"), ("long", "/very/long")];
        let resolved = [("/l", "/very/long/real/root")];
        assert_eq!(
            longest(&roots, &resolved, "/very/long/real/root/f"),
            some("short", "f")
        );
        assert_eq!(
            longest(&roots, &resolved, "/very/long/f"),
            some("long", "f")
        );
        let roots = [("b", "/x/y"), ("a", "/link")];
        let resolved = [("/link", "/x/y")];
        assert_eq!(longest(&roots, &resolved, "/x/y/f"), some("a", "f"));
    }

    /// friendly_repository over a resolved graph: local_path_override roots
    /// nested inside each other and inside the workspace name the innermost
    /// repository (genuine checks the workspace first: the documented
    /// divergence in docs/REPOSITORY_RULES.md), with the workspace given as
    /// is or through a symlink, paths spelled raw or canonically.
    #[cfg(unix)]
    #[test]
    fn friendly_repository_names_the_innermost_materialized_root() {
        let f = Fixture::new();
        f.write(
            "main/MODULE.bazel",
            "module(name='main')\nbazel_dep(name='outer',version='1')\nlocal_path_override(module_name='outer',path='vendor/outer')\nbazel_dep(name='inner',version='1')\nlocal_path_override(module_name='inner',path='vendor/outer/inner')\n",
        );
        f.write("main/vendor/outer/MODULE.bazel", "module(name='outer')\n");
        f.write(
            "main/vendor/outer/inner/MODULE.bazel",
            "module(name='inner')\n",
        );
        std::os::unix::fs::symlink(f.0.join("main"), f.0.join("link")).unwrap();
        let main = std::fs::canonicalize(f.0.join("main")).unwrap();
        for root in [f.0.join("main"), f.0.join("link")] {
            let repos = RepositorySet::new(root.clone());
            repos.resolve_graph().unwrap();
            let at = |path: PathBuf| {
                repos
                    .friendly_repository(&path)
                    .map(|(name, relative)| (name, relative.to_str().unwrap().to_owned()))
            };
            let some = |name: &str, relative: &str| Some((name.to_owned(), relative.to_owned()));
            assert_eq!(
                at(main.join("vendor/outer/inner/x.txt")),
                some("inner+", "x.txt")
            );
            assert_eq!(at(main.join("vendor/outer/y.txt")), some("outer+", "y.txt"));
            assert_eq!(
                at(main.join("vendor/outer-sibling/z")),
                some("", "vendor/outer-sibling/z")
            );
            assert_eq!(at(root.join("src/a")), some("", "src/a"));
            assert_eq!(at(main.join("src/a")), some("", "src/a"));
            assert_eq!(at(f.0.join("elsewhere/a")), None);
        }
    }

    /// Review i20: a path in the repository store is never keyed to the
    /// main repository — the cache inside the workspace (the default
    /// layout) behaves like a cache outside it — and a lockfile key naming
    /// the store through the workspace or absolutely is outdated, whether
    /// the workspace is spelled as given (here through a symlink) or
    /// canonically. Other workspace paths, the cache directory outside the
    /// store included, keep their `@@//` keys and current values.
    #[cfg(unix)]
    #[test]
    fn store_paths_never_key_to_the_workspace_and_store_lock_keys_are_outdated() {
        use crate::lockfile_extensions::{FriendlyPath, InputProbe as _};
        let f = Fixture::new();
        let workspace = f.0.join("ws");
        let store = workspace.join("bazel-rs-out/repositories");
        f.write(
            "ws/bazel-rs-out/repositories/direct/trees/abc/file.txt",
            "old",
        );
        f.write("ws/src/file.txt", "source");
        std::os::unix::fs::symlink(&workspace, f.0.join("link")).unwrap();
        let key = |repository: Option<&str>, path: &str| FriendlyPath {
            repository: repository.map(str::to_owned),
            path: path.to_owned(),
        };
        for root in [workspace.clone(), f.0.join("link")] {
            let repos = RepositorySet::new(root.clone());
            for spelled in [
                root.join("bazel-rs-out/repositories/direct/trees/abc/file.txt"),
                store.join("direct/trees/abc/file.txt"),
                store.join("direct/trees"),
            ] {
                assert!(repos.in_repository_store(&spelled), "{spelled:?}");
                assert_eq!(repos.friendly_repository(&spelled), None, "{spelled:?}");
            }
            // A repository's directory (its slot) names that repository,
            // genuine's `<output_base>/external/<name>/rel`; a digest-named
            // or scratch entry there names none.
            for spelled in [
                root.join("bazel-rs-out/repositories/external/+r+sib/pkg/f.txt"),
                store.join("external/+r+sib/pkg/f.txt"),
            ] {
                assert_eq!(
                    repos.friendly_repository(&spelled),
                    Some(("+r+sib".to_owned(), PathBuf::from("pkg/f.txt"))),
                    "{spelled:?}"
                );
            }
            for spelled in [
                store.join("external/#long-0123/f"),
                store.join("external/.bind-1-2"),
                store.join("external"),
            ] {
                assert_eq!(repos.friendly_repository(&spelled), None, "{spelled:?}");
            }
            for (spelled, relative) in [
                (root.join("src/file.txt"), "src/file.txt"),
                (workspace.join("src/file.txt"), "src/file.txt"),
                (
                    root.join("bazel-rs-out/actions/x"),
                    "bazel-rs-out/actions/x",
                ),
            ] {
                assert!(!repos.in_repository_store(&spelled), "{spelled:?}");
                assert_eq!(
                    repos.friendly_repository(&spelled),
                    Some((String::new(), PathBuf::from(relative)))
                );
            }
            let probe = LockInputProbe(&repos);
            for stale in [
                key(
                    Some(""),
                    "bazel-rs-out/repositories/direct/trees/abc/file.txt",
                ),
                key(
                    None,
                    store.join("direct/trees/abc/file.txt").to_str().unwrap(),
                ),
                key(Some(""), "bazel-rs-out/repositories/direct/trees/abc"),
            ] {
                let reason = probe.file(&stale).unwrap_err();
                assert!(reason.contains("native repository store"), "{reason}");
                assert_eq!(probe.dirents(&stale).unwrap_err(), reason);
            }
            assert_eq!(
                probe.file(&key(Some(""), "src/file.txt")).unwrap(),
                format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"source"))
            );
            assert_eq!(
                probe.file(&key(Some(""), "src/missing.txt")).unwrap(),
                "ENOENT"
            );
        }
    }

    #[test]
    fn versioned_host_envelope_intentionally_migrates_old_constant_repository_identity() {
        let cache = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let inputs = crate::repository_ctx::ExecutionInputs::default();
        let legacy = serde_json::to_vec(&inputs).unwrap();
        assert_eq!(legacy, br#"{"templates":[]}"#);
        let host = crate::host_os::HostMetadata::fixture("linux", "amd64", "linux");
        let current = crate::host_os::repository_inputs(&host, &inputs).unwrap();
        let run = |bytes: &[u8], warm_world_unchanged: bool| {
            crate::repository_store::materialize(
                cache.path(),
                "same-key",
                b"same-spec",
                b"same-provenance",
                move |_, _| Ok(warm_world_unchanged),
                |stage| {
                    std::fs::write(stage.join("constant"), b"same-content").unwrap();
                    Ok(crate::repository_store::Executed {
                        inputs: bytes.to_vec(),
                        recorded: Vec::new(),
                        resolved: Vec::new(),
                        reproducible: false,
                    })
                },
            )
            .unwrap()
            .0
        };
        let old_root = run(&legacy, true);
        // The host envelope change is a runtime-input change: the recorded
        // world differs, so the publication refetches under a new identity.
        let new_root = run(&current, false);
        assert_ne!(old_root, new_root);
        assert_eq!(new_root, run(&current, true));
        assert_eq!(old_root, run(&legacy, false));
    }

    fn environment_fixture(ordinary: bool, declaration: &str, body: &str) -> Fixture {
        let f = Fixture::new();
        f.write("BUILD", "");
        f.write("rules.bzl", &format!("def implementation(ctx):\n    {body}\nR = repository_rule(implementation, environ={declaration})\n"));
        if ordinary {
            f.write(
                "MODULE.bazel",
                "e=use_extension('//:extension.bzl','extension')\nuse_repo(e,'repo','other')\n",
            );
            f.write("extension.bzl", "load(':rules.bzl', 'R')\ndef implementation(ctx):\n    R(name='repo')\n    R(name='other')\nextension=module_extension(implementation)\n");
        } else {
            f.write(
                "MODULE.bazel",
                "r=use_repo_rule('//:rules.bzl','R')\nr(name='repo')\nr(name='other')\n",
            );
        }
        f
    }

    #[test]
    fn recorded_mapping_lookups_are_checked_exactly() {
        let f = environment_fixture(false, "[]", "ctx.file('value', 'constant')");
        let repos = RepositorySet::new(f.0.clone());
        let workspace = f.0.clone();
        let tree = f.0.join("no-tree");
        let current = crate::loading::current_repo_mapping(&repos, "", "repo")
            .expect("@repo resolves")
            .expect("@repo is visible");
        let unchanged = |json: serde_json::Value| {
            crate::repository_warm::unchanged(
                &repos,
                &workspace,
                &tree,
                &serde_json::to_vec(&json).unwrap(),
            )
            .unwrap()
        };
        // The lookup as it resolves now: unchanged.
        assert!(unchanged(serde_json::json!({
            "version": 5, "mappings": [["", "repo", current]]
        })));
        // Another result, or a recorded "not visible" that now resolves.
        assert!(!unchanged(serde_json::json!({
            "version": 5, "mappings": [["", "repo", "+other+thing"]]
        })));
        assert!(!unchanged(serde_json::json!({
            "version": 5, "mappings": [["", "repo", null]]
        })));
        // A name still not visible stays unchanged.
        assert!(unchanged(serde_json::json!({
            "version": 5, "mappings": [["", "nowhere", null]]
        })));
        // Version 5 is written only with lookups, lookups only as version 5.
        assert!(!unchanged(serde_json::json!({"version": 5})));
        assert!(!unchanged(serde_json::json!({
            "version": 4, "trees": [["x", "direct/trees/y"]], "mappings": [["", "repo", current]]
        })));
        assert!(!unchanged(serde_json::json!({
            "version": 2, "mappings": [["", "repo", current]]
        })));
        assert!(unchanged(serde_json::json!({"version": 2})));
    }

    #[test]
    fn warm_reuse_validates_label_recorded_inputs() {
        // Label reads record main-repository labels in their bare `//pkg:name`
        // form; warm revalidation must resolve them (and refetch on change).
        let f = Fixture::new();
        f.write("BUILD", "");
        f.write("data.txt", "stable");
        f.write(
            "rules.bzl",
            "def implementation(ctx):\n    ctx.read(Label('//:data.txt'))\n    ctx.file('value', 'constant')\nR = repository_rule(implementation)\n",
        );
        f.write(
            "MODULE.bazel",
            "r=use_repo_rule('//:rules.bzl','R')\nr(name='repo')\n",
        );
        let repos = RepositorySet::new(f.0.clone());
        let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
        let first = repos.root(&canonical).unwrap().to_path_buf();
        assert_eq!(std::fs::read(first.join("value")).unwrap(), b"constant");
        // A fresh repository set (a new process) reuses the publication: the
        // recorded Label input still resolves to unchanged bytes.
        let warm = RepositorySet::new(f.0.clone());
        assert_eq!(warm.root(&canonical).unwrap(), first);
        let trees = f.0.join("bazel-rs-out/repositories/direct/trees");
        let count = std::fs::read_dir(&trees)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(count, 1);
        // Changed label input bytes refetch under a new identity.
        std::fs::write(f.0.join("data.txt"), "changed").unwrap();
        let changed = RepositorySet::new(f.0.clone());
        let second = changed.root(&canonical).unwrap().to_path_buf();
        assert_ne!(second, first);
    }

    /// W6 review F2 follow-ups: `@a` records a read of `@b//:file.txt` and
    /// `@b` one of `@c//:file.txt`, so the sequential engine's (warm)
    /// evaluation of `@a` demands `@b`, whose evaluation demands `@c`. A
    /// loading worker's probe of `@a` obtains `@b` in its own scope — and
    /// `@b`'s nested probe `@c` in its own — and stores it with `@a`'s
    /// publication (`@c` with `@b`'s); the worker's unit records only
    /// `@a`, also when it computes `@a`'s ignored subdirectories. None of
    /// them counts for keys until the sequential engine obtains `@a` — the
    /// coordinator's demand of the filled slot, the commit of a unit that
    /// obtained it, a shared-cache hit on one of its `.bzl` modules, or a
    /// hit of its ignored subdirectories (review FU1 of 6474766) — and
    /// then all three do: with `@a` a direct repository, and with `@a`
    /// generated by a module extension (an ordinary root's probe).
    #[test]
    fn a_probed_root_counts_with_the_roots_its_probe_obtained() {
        use crate::repository_demand::{no_demand, reuse_only};
        for generated in [false, true] {
            let f = Fixture::new();
            f.write("BUILD", "");
            f.write(
                "rules.bzl",
                "def implementation(ctx):\n    if ctx.attr.read_from:\n        ctx.read(ctx.attr.read_from)\n    ctx.file('BUILD.bazel', '')\n    ctx.file('file.txt', 'data')\nR = repository_rule(implementation, attrs = {'read_from': attr.label()})\n",
            );
            let chain = "r=use_repo_rule('//:rules.bzl','R')\nr(name='early')\nr(name='c')\nr(name='b', read_from='@c//:file.txt')\n";
            if generated {
                f.write(
                    "extension.bzl",
                    "load(':rules.bzl', 'R')\ndef implementation(ctx):\n    R(name='a', read_from='@b//:file.txt')\nextension=module_extension(implementation)\n",
                );
                f.write(
                    "MODULE.bazel",
                    &format!(
                        "{chain}e=use_extension('//:extension.bzl','extension')\nuse_repo(e,'a')\n"
                    ),
                );
            } else {
                f.write(
                    "MODULE.bazel",
                    &format!("{chain}r(name='a', read_from='@b//:file.txt')\n"),
                );
            }
            let cold = RepositorySet::new(f.0.clone());
            let canonical = |name: &str| {
                cold.parse(&format!("@{name}//:file.txt"), "", "")
                    .unwrap()
                    .repository
            };
            let (early, a, b, c) = (
                canonical("early"),
                canonical("a"),
                canonical("b"),
                canonical("c"),
            );
            // `@a` is an ordinary (extension-generated) repository exactly
            // when `generated`.
            assert_eq!(
                cold.direct_runtime()
                    .unwrap()
                    .catalog
                    .repositories
                    .contains_key(a.as_str()),
                !generated
            );
            cold.root(&a).unwrap();
            let file_of = |root: &Path| std::fs::canonicalize(root.join("file.txt")).unwrap();
            let files = [&a, &b, &c].map(|name| (name, file_of(cold.root(name).unwrap())));
            let key = |name: &str| Some((name.to_owned(), PathBuf::from("file.txt")));
            for obtained_by in ["demand", "commit", "cache hit", "ignored hit"] {
                let context = format!("generated={generated} {obtained_by}");
                // A new invocation: the coordinator prepares the groups.
                let warm = RepositorySet::new(f.0.clone());
                warm.root(&early).unwrap();
                if generated {
                    warm.mapping(&a).unwrap();
                }
                let unit = {
                    let _guard = no_demand();
                    let _reuse = reuse_only();
                    let unit = UnitRoots::record();
                    warm.root(&a).unwrap();
                    // A second obtain (a cache hit) records nothing new;
                    // nor does filling the ignored-subdirectories memo.
                    warm.note_obtained(&a);
                    warm.ignored_subdirectories(&a).unwrap();
                    unit.finish()
                };
                assert_eq!(unit, std::slice::from_ref(&a), "{context}");
                let runtime = warm.direct_runtime().unwrap();
                let slot = |name: &str| runtime.root_slot(name).unwrap();
                assert_eq!(slot(&a).obtained(), std::slice::from_ref(&b), "{context}");
                assert_eq!(slot(&b).obtained(), std::slice::from_ref(&c), "{context}");
                assert!(slot(&c).ready().is_some(), "{context}");
                for (_, file) in &files {
                    assert_eq!(warm.friendly_repository(file), None, "{context}");
                }
                match obtained_by {
                    "demand" => {
                        warm.root(&a).unwrap();
                    }
                    "commit" => warm.note_committed_roots(&unit),
                    "cache hit" => warm.note_obtained(&a),
                    _ => {
                        warm.ignored_subdirectories(&a).unwrap();
                    }
                }
                for (name, file) in &files {
                    assert_eq!(warm.friendly_repository(file), key(name), "{context}");
                }
            }
        }
    }

    /// W6R: an extension-generated repository's spec key reads its
    /// declared environment once per invocation (the key is cached per
    /// name). A worker's warm-reuse probe may compute it first and miss
    /// (here: nothing is published yet), its observations dropped with the
    /// probe; the sequential engine's own computation, a cache hit, still
    /// records the environment value: the entry's captured set replays.
    #[test]
    fn a_spec_key_hit_after_a_probe_miss_records_the_declared_environment() {
        use crate::observed_fs::tests_support::record_this_thread;
        use crate::repository_demand::{no_demand, reuse_only};
        let f = environment_fixture(true, "['SYNTHETIC']", "ctx.file('value', 'constant')");
        let reader = crate::repository_environment::tests::Reader::new(Ok(Some("v".into())));
        let repos = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
        let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
        // The coordinator prepares the extension group (outside the window).
        repos.mapping(&canonical).unwrap();
        let window = record_this_thread();
        {
            let _guard = no_demand();
            let _reuse = reuse_only();
            let unit = crate::observed_fs::unit_scope();
            let missed = repos.root(&canonical).unwrap_err();
            assert!(
                crate::repository_demand::is_needs_repository(&missed),
                "{missed}"
            );
            // The build never commits this unit.
            drop(unit);
        }
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
        assert!(window.recorder.snapshot().env.is_empty());
        let (prepared, repository) = repos.ordinary_repository(&canonical).unwrap();
        prepared.spec_key(&repos, repository).unwrap();
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
        let env = window.recorder.snapshot().env;
        assert_eq!(
            env.iter()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["SYNTHETIC"]
        );
    }

    /// The engines' symlinked-source memos key on [`RepositorySet::link_roots`]
    /// (`Engine::source_target`): the policy's very list, the same `Arc`
    /// as long as no root is added, a new one once one is.
    #[test]
    fn link_roots_is_the_policys_list_until_a_root_is_added() {
        let f = Fixture::new();
        f.write("BUILD", "");
        f.write(
            "rules.bzl",
            "def implementation(ctx):\n    ctx.file('BUILD.bazel', '')\nR = repository_rule(implementation)\n",
        );
        f.write(
            "MODULE.bazel",
            "r=use_repo_rule('//:rules.bzl','R')\nr(name='early')\nr(name='late')\n",
        );
        let set = RepositorySet::new(f.0.clone());
        let canonical = |name: &str| {
            set.parse(&format!("@{name}//:BUILD.bazel"), "", "")
                .unwrap()
                .repository
        };
        let (early, late) = (canonical("early"), canonical("late"));
        set.root(&early).unwrap();
        let first = set.link_roots().unwrap();
        assert!(Arc::ptr_eq(&first, &set.link_roots().unwrap()));
        assert!(Arc::ptr_eq(&first, &set.link_policy("").others));
        assert!(!first.iter().any(|(name, _)| name == &*late));
        set.root(&late).unwrap();
        let second = set.link_roots().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(second.iter().any(|(name, _)| name == &*late));
        assert!(Arc::ptr_eq(&second, &set.link_policy("").others));
    }

    /// W6R: while the analysis snapshot records, the link policy holds the
    /// roots as the sequential engine sees them — a root a worker's probe
    /// published is not among them until the sequential engine obtains it
    /// (outside the window it is: published trees anchor links in any
    /// order) — and records no canonical form; the end of planning records
    /// every counting root's, the store's and the blocked prefixes' once.
    #[test]
    fn the_link_policy_holds_the_sequential_roots_while_recording() {
        use crate::observed_fs::tests_support::record_this_thread;
        use crate::repository_demand::{no_demand, reuse_only};
        let f = Fixture::new();
        f.write("BUILD", "");
        f.write(
            "rules.bzl",
            "def implementation(ctx):\n    ctx.file('BUILD.bazel', '')\n    ctx.file('file.txt', 'data')\nR = repository_rule(implementation)\n",
        );
        f.write(
            "MODULE.bazel",
            "r=use_repo_rule('//:rules.bzl','R')\nr(name='early')\nr(name='data')\n",
        );
        let cold = RepositorySet::new(f.0.clone());
        let canonical = |name: &str| {
            cold.parse(&format!("@{name}//:file.txt"), "", "")
                .unwrap()
                .repository
        };
        let (early, data) = (canonical("early"), canonical("data"));
        cold.root(&data).unwrap();
        let warm = RepositorySet::new(f.0.clone());
        warm.root(&early).unwrap();
        let window = record_this_thread();
        {
            let _guard = no_demand();
            let _reuse = reuse_only();
            let unit = crate::observed_fs::unit_scope();
            warm.root(&data).unwrap();
            drop(unit);
        }
        let holds = |policy: &crate::source_links::LinkPolicy, name: &str| {
            policy.others.iter().any(|(other, _)| other == name)
        };
        let canons = |recording: &crate::observed_fs::Recording| -> Vec<PathBuf> {
            recording
                .observations
                .iter()
                .filter(|(_, observation)| observation.op == crate::observed_fs::Op::Canon)
                .map(|(path, _)| path.clone())
                .collect()
        };
        let policy = warm.link_policy("");
        assert!(holds(&policy, &early) && !holds(&policy, &data));
        assert!(canons(&window.recorder.snapshot()).is_empty());
        drop(window);
        assert!(holds(&warm.link_policy(""), &data));
        let window = record_this_thread();
        // The demand replays the probe's observations (its CANON of the
        // workspace root among them); the policy adds none.
        warm.root(&data).unwrap();
        let probed = canons(&window.recorder.snapshot());
        assert!(holds(&warm.link_policy(""), &data));
        assert_eq!(canons(&window.recorder.snapshot()), probed);
        let window = record_this_thread();
        warm.record_link_anchors();
        let recorded = canons(&window.recorder.snapshot());
        let mut expected: Vec<PathBuf> = warm
            .sequential_roots()
            .into_iter()
            .map(|(_, root)| root)
            .chain(warm.link_blocked_prefixes())
            .collect();
        expected.push(warm.source_cache_path().unwrap().to_path_buf());
        expected.sort();
        expected.dedup();
        let mut recorded_sorted = recorded.clone();
        recorded_sorted.sort();
        assert_eq!(recorded_sorted, expected);
        for root in [warm.root(&early).unwrap(), warm.root(&data).unwrap()] {
            assert!(recorded.iter().any(|path| path == root), "{root:?}");
        }
    }

    /// W6R, the observations twin of
    /// [`a_probed_root_counts_with_the_roots_its_probe_obtained`]: the chain
    /// `@a` → `@b` → `@c` of recorded reads, and a load unit of `@a`'s
    /// root package (`load(':defs.bzl')`) on a worker. What the probes
    /// observed (the three trees' REPO records, the recorded inputs' reads)
    /// travels with the publications, what the unit observed with the unit,
    /// what `defs.bzl` and the ignored subdirectories observed with their
    /// memo entries. None of it reaches the recording before the sequential
    /// engine obtains `@a`, and then exactly what that obtain observes at
    /// threads 1: a demand (the probes'), the unit's commit (everything), a
    /// load of `@a//sub` that hits the `.bzl` cache (the probes', the
    /// module's, the ignored lookup's), an ignored-subdirectories hit (the
    /// probes', the ignored lookup's). One kill switch per hook breaks it.
    #[test]
    fn a_probed_roots_observations_reach_the_recording_where_it_counts() {
        use crate::observed_fs::tests_support::{hook_off, record_this_thread};
        use crate::observed_fs::{Hook, Op};
        use crate::repository_demand::{no_demand, reuse_only};
        let f = Fixture::new();
        f.write("BUILD", "");
        f.write(
            "rules.bzl",
            "def implementation(ctx):\n    if ctx.attr.read_from:\n        ctx.read(ctx.attr.read_from)\n    ctx.file('BUILD.bazel', \"load(':defs.bzl', 'X')\\nexports_files(['file.txt'])\\n\")\n    ctx.file('sub/BUILD.bazel', \"load('//:defs.bzl', 'X')\\n\")\n    ctx.file('defs.bzl', 'X = 1\\n')\n    ctx.file('file.txt', 'data')\nR = repository_rule(implementation, attrs = {'read_from': attr.label()})\n",
        );
        f.write(
            "MODULE.bazel",
            "r=use_repo_rule('//:rules.bzl','R')\nr(name='early')\nr(name='c')\nr(name='b', read_from='@c//:file.txt')\nr(name='a', read_from='@b//:file.txt')\n",
        );
        let cold = RepositorySet::new(f.0.clone());
        let canonical = |name: &str| {
            cold.parse(&format!("@{name}//:file.txt"), "", "")
                .unwrap()
                .repository
        };
        let (early, a, b, c) = (
            canonical("early"),
            canonical("a"),
            canonical("b"),
            canonical("c"),
        );
        cold.root(&a).unwrap();
        let roots: Vec<PathBuf> = [&a, &b, &c]
            .map(|name| cold.root(name).unwrap().to_path_buf())
            .to_vec();
        // What each obtain must bring: the probes' (`P`), the module's
        // (`D`), the ignored lookup's (`I`), the unit's own (`U`).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Part {
            Probes,
            Module,
            Ignored,
            Unit,
        }
        let parts = |recording: &crate::observed_fs::Recording| -> Vec<Part> {
            let observed = |path: PathBuf, op: Op| {
                recording
                    .observations
                    .iter()
                    .any(|(seen, observation)| *seen == path && observation.op == op)
            };
            let probes = roots
                .iter()
                .all(|root| recording.repositories.iter().any(|tree| tree.root == *root))
                && observed(roots[1].join("file.txt"), Op::Read)
                && observed(roots[2].join("file.txt"), Op::Read);
            let mut found = Vec::new();
            if probes {
                found.push(Part::Probes);
            }
            if observed(roots[0].join("defs.bzl"), Op::Read) {
                found.push(Part::Module);
            }
            if observed(roots[0].join(".bazelignore"), Op::Stat) {
                found.push(Part::Ignored);
            }
            if observed(roots[0].join("BUILD.bazel"), Op::Read) {
                found.push(Part::Unit);
            }
            found
        };
        type Obtain = fn(&Arc<RepositorySet>, &str, crate::package::LoadUnit);
        let obtains: [(&str, Obtain, &[Part]); 4] = [
            (
                "demand",
                |warm, a, _| {
                    warm.root(a).unwrap();
                },
                &[Part::Probes],
            ),
            (
                "commit",
                |warm, _, unit| {
                    warm.note_committed_roots(&unit.roots);
                    crate::observed_fs::commit(unit.observations);
                },
                &[Part::Probes, Part::Module, Part::Ignored, Part::Unit],
            ),
            (
                "cache hit",
                |warm, a, _| {
                    let sub = PackageId {
                        repository: a.to_owned(),
                        package: "sub".to_owned(),
                    };
                    crate::package::evaluate_in(warm.clone(), &sub).unwrap();
                },
                &[Part::Probes, Part::Module, Part::Ignored],
            ),
            (
                "ignored hit",
                |warm, a, _| {
                    warm.ignored_subdirectories(a).unwrap();
                },
                &[Part::Probes, Part::Ignored],
            ),
        ];
        // Every hook on: exactly the parts; one hook off: the parts it
        // carries are missing at the obtain (the unit's frame: everything
        // the unit observed is there before any obtain).
        let switches: [Option<Hook>; 5] = [
            None,
            Some(Hook::Probe),
            Some(Hook::Bzl),
            Some(Hook::Ignored),
            Some(Hook::Unit),
        ];
        for (name, obtain, expected) in obtains {
            for off in switches {
                let context = format!("{name}, hook off: {off:?}");
                let warm = Arc::new(RepositorySet::new(f.0.clone()));
                warm.root(&early).unwrap();
                let window = record_this_thread();
                let _off = off.map(hook_off);
                let unit = {
                    let _guard = no_demand();
                    let _reuse = reuse_only();
                    let root_package = PackageId {
                        repository: a.to_string(),
                        package: String::new(),
                    };
                    let unit = crate::package::evaluate_load_unit(warm.clone(), &root_package);
                    assert!(unit.result.is_ok(), "{context}: {:?}", unit.result.err());
                    unit
                };
                assert_eq!(unit.roots, std::slice::from_ref(&a), "{context}");
                let before = parts(&window.recorder.snapshot());
                if off == Some(Hook::Unit) {
                    assert!(
                        before.contains(&Part::Unit),
                        "{context}: the unit recorded at once"
                    );
                    continue;
                }
                assert!(before.is_empty(), "{context}: before the obtain {before:?}");
                obtain(&warm, &a, unit);
                let after = parts(&window.recorder.snapshot());
                let wanted: Vec<Part> = expected
                    .iter()
                    .copied()
                    .filter(|part| match (off, part) {
                        (Some(Hook::Probe), Part::Probes) => false,
                        (Some(Hook::Bzl), Part::Module) => name != "cache hit",
                        (Some(Hook::Ignored), Part::Ignored) => {
                            !matches!(name, "cache hit" | "ignored hit")
                        }
                        _ => true,
                    })
                    .collect();
                assert_eq!(after, wanted, "{context}");
            }
        }
    }

    #[test]
    fn direct_and_ordinary_environment_content_identity_restore_and_demand_memoization() {
        use crate::repository_environment::{Watch, tests::Reader};
        for ordinary in [false, true] {
            for (declaration, body, output_changes) in [
                ("['SYNTHETIC']", "ctx.file('value', 'constant')", false),
                (
                    "[]",
                    "ctx.getenv('SYNTHETIC')\n    ctx.file('value', 'constant')",
                    false,
                ),
                (
                    "('SYNTHETIC',)",
                    "ctx.file('value', ctx.getenv('SYNTHETIC'))",
                    true,
                ),
            ] {
                let f = environment_fixture(ordinary, declaration, body);
                let run = |value: &str, unrelated: bool| {
                    let reader = Reader::new(Ok(Some(value.into())));
                    let repos =
                        RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
                    let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                    // Nothing is read before the repository is demanded.
                    assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
                    if unrelated {
                        Watch::default()
                            .observe(repos.environment(), "UNRELATED")
                            .unwrap();
                    }
                    let root = repos.root(&canonical).unwrap().to_path_buf();
                    assert_eq!(
                        std::fs::read(root.join("value")).unwrap(),
                        if output_changes {
                            value.as_bytes()
                        } else {
                            b"constant"
                        }
                    );
                    // In-set demand memoization: a second demand never reads.
                    let calls = reader.calls.load(Ordering::SeqCst);
                    assert!(calls >= 1);
                    assert_eq!(repos.clone().root(&canonical).unwrap(), root);
                    assert_eq!(reader.calls.load(Ordering::SeqCst), calls);
                    // Only inventory, digests and watch-probe NAMES persist
                    // (a native policy: Bazel's own .marker stores ENV:
                    // values in plain text; the native manifest never
                    // persists environment VALUES).
                    for entry in
                        std::fs::read_dir(f.0.join("bazel-rs-out/repositories/direct/manifests"))
                            .unwrap()
                    {
                        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                        let text = String::from_utf8(bytes).unwrap();
                        assert!(!text.contains("SyntheticSecret"));
                        let manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(manifest.as_object().unwrap().len(), 6);
                        assert_eq!(manifest["profile"], "direct-file-template-v1");
                    }
                    root
                };
                // A fresh repository set (a new process) with the same cache
                // and environment reuses the publication without executing.
                let first = run("SyntheticSecretFirst", false);
                assert_eq!(run("SyntheticSecretFirst", true), first);
                // A changed environment value is a changed repository input:
                // declared values re-key the specification before execution,
                // observed values fail warm revalidation; both refetch.
                assert_ne!(run("SyntheticSecretChanged", false), first);
                // Restoring the value restores the publication (the trees are
                // content-addressed, so no re-publication happens either).
                assert_eq!(run("SyntheticSecretFirst", false), first);
            }
        }
    }

    #[test]
    fn warm_repository_reuse_never_reexecutes_the_rule() {
        // Across fresh repository sets (processes) with unchanged inputs the
        // repository rule must not run again: the implementation appends to a
        // counter file outside the repository (execute is a host facility,
        // recorded only as a name), so one line after a warm demand proves
        // pure publication reuse.
        for ordinary in [false, true] {
            let counter = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
            std::fs::write(counter.path().join("executions"), b"").unwrap();
            let script = format!(
                "ctx.execute(['sh', '-c', 'echo run >> {}'])\n    ctx.file('value', 'constant')",
                counter.path().join("executions").display()
            );
            let f = environment_fixture(ordinary, "[]", &script);
            let run = || {
                let repos = RepositorySet::new(f.0.clone());
                let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                repos.root(&canonical).unwrap().to_path_buf()
            };
            let first = run();
            let warm = run();
            assert_eq!(warm, first);
            assert_eq!(std::fs::read(warm.join("value")).unwrap(), b"constant");
            assert_eq!(
                std::fs::read_to_string(counter.path().join("executions")).unwrap(),
                "run\n"
            );
            let trees = f.0.join("bazel-rs-out/repositories/direct/trees");
            let count = std::fs::read_dir(&trees)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                .count();
            assert_eq!(count, 1, "warm demand published a new tree");
        }
    }

    #[test]
    fn unused_and_prepared_declarations_do_not_capture_environment() {
        use crate::repository_environment::tests::Reader;
        for ordinary in [false, true] {
            let f = environment_fixture(ordinary, "['SYNTHETIC']", "fail('must not run')");
            let reader = Reader::new(Ok(None));
            let repos = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
            let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
            assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
            repos.mapping(&canonical).unwrap();
            if ordinary {
                let (prepared, repository) = repos.ordinary_repository(&canonical).unwrap();
                assert!(
                    String::from_utf8_lossy(&prepared.framed_provenance(repository).unwrap())
                        .contains("environ")
                );
            } else {
                let runtime = repos.direct_runtime().unwrap();
                repos
                    .prepare_direct_group(
                        &runtime.catalog.repositories[canonical.as_str()].group_id,
                    )
                    .unwrap();
            }
            assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
            assert!(!f.0.join("bazel-rs-out").exists());
        }
    }

    #[test]
    fn environment_capture_and_callback_errors_never_publish_and_demand_errors_are_cached() {
        use crate::repository_environment::{ReadError, tests::Reader};
        for ordinary in [false, true] {
            for reader_failure in [false, true] {
                let f = environment_fixture(
                    ordinary,
                    "['SYNTHETIC']",
                    "ctx.file('partial', 'safe')\n    ctx.getenv('SYNTHETIC')\n    fail('deliberate failure')",
                );
                let reader = Reader::new(if reader_failure {
                    Err(ReadError)
                } else {
                    Ok(Some("SyntheticSecret".into()))
                });
                let repos = RepositorySet::new(f.0.clone()).with_environment_reader(reader.clone());
                let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
                let error = repos.root(&canonical).unwrap_err();
                assert!(!error.contains("SyntheticSecret"));
                assert!(
                    error.contains(if reader_failure {
                        "environment read failed"
                    } else {
                        "deliberate failure"
                    }),
                    "{error}"
                );
                assert_eq!(repos.clone().root(&canonical).unwrap_err(), error);
                assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
                for subdir in ["trees", "manifests"] {
                    assert_eq!(
                        std::fs::read_dir(
                            f.0.join("bazel-rs-out/repositories/direct").join(subdir)
                        )
                        .unwrap()
                        .count(),
                        0
                    );
                }
                // The slot's lock files persist; nothing else does (no
                // repository directory either).
                assert!(
                    std::fs::read_dir(f.0.join("bazel-rs-out/repositories/direct/locks"))
                        .unwrap()
                        .all(|entry| entry
                            .unwrap()
                            .file_name()
                            .to_str()
                            .unwrap()
                            .starts_with("slot-"))
                );
                assert!(
                    std::fs::read_dir(f.0.join("bazel-rs-out/repositories/external"))
                        .map_or(true, |mut entries| entries.next().is_none())
                );
            }
        }
    }

    #[test]
    fn environment_provenance_omission_keeps_legacy_field_order_and_profile() {
        let f = environment_fixture(true, "[]", "return None");
        let repos = RepositorySet::new(f.0.clone());
        let canonical = repos.parse("@repo//:value", "", "").unwrap().repository;
        let (prepared, repository) = repos.ordinary_repository(&canonical).unwrap();
        let before = serde_json::to_string(repository).unwrap();
        assert!(!before.contains("environ"));
        let legacy = serde_json::json!({
            "definition_identity": repository.definition.identity,
            "schema": repository.definition.schema,
            "local": repository.definition.local,
            "attributes": repository.attributes,
            "canonical_name": repository.canonical_name,
            "original_name": repository.original_name,
        });
        assert_eq!(before, serde_json::to_string(&legacy).unwrap());
        let mut changed = OrdinaryRepository {
            definition: repository.definition.clone(),
            attributes: repository.attributes.clone(),
            explicit: repository.explicit.clone(),
            canonical_name: repository.canonical_name.clone(),
            original_name: repository.original_name.clone(),
            root: DemandSlot::new(),
        };
        changed.definition.environ =
            crate::repository_environment::DeclaredEnvironment::from_names(
                [Ok("SYNTHETIC")],
                &mut crate::repository_budget::HostBudget::default(),
            )
            .unwrap();
        let mut with_environ = serde_json::to_value(&changed).unwrap();
        assert_eq!(
            with_environ
                .as_object_mut()
                .unwrap()
                .remove("environ")
                .unwrap(),
            serde_json::json!(["SYNTHETIC"])
        );
        assert_eq!(serde_json::to_string(&with_environ).unwrap(), before);
        let provenance: serde_json::Value =
            serde_json::from_slice(prepared.provenance().unwrap()).unwrap();
        assert_eq!(provenance["profile"], "ordinary-file-template-v3");
    }

    #[test]
    fn cloned_repository_handles_share_graph_and_fresh_configuration_does_not_mutate_them() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<RepositorySet>();
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='before')\n");
        let original = RepositorySet::new(f.0.clone()).with_source_cache("first".into());
        let cloned = original.clone();
        let graph = original.resolve_graph().unwrap();
        assert!(std::ptr::eq(graph, cloned.resolve_graph().unwrap()));
        f.write("MODULE.bazel", "module(name='after')\n");
        let fresh = cloned.with_source_cache("second".into());
        assert_ne!(original.state.runtime_id, fresh.state.runtime_id);
        assert!(fresh.state.direct.get().is_none());
        assert_eq!(
            original
                .resolve_graph()
                .unwrap()
                .root
                .module
                .as_ref()
                .unwrap()
                .name,
            "before"
        );
        assert_eq!(
            fresh
                .resolve_graph()
                .unwrap()
                .root
                .module
                .as_ref()
                .unwrap()
                .name,
            "after"
        );
        assert_eq!(original.source_cache_path().unwrap(), f.0.join("first"));
        assert_eq!(fresh.source_cache_path().unwrap(), f.0.join("second"));
    }

    #[test]
    fn main_and_canonical_parsing_are_lazy_even_with_broken_module() {
        let f = Fixture::new();
        for module in [None, Some("not valid MODULE syntax !!!")] {
            if let Some(module) = module {
                f.write("MODULE.bazel", module);
            }
            let repos = RepositorySet::new(f.0.clone());
            assert_eq!(repos.root("").unwrap(), f.0);
            for input in ["//p:x", ":x", "@//p:x", "@@//p:x", "@@dep+//p:x"] {
                let bound = repos.resolution_size_bound(input, "", "p").unwrap();
                assert!(bound >= repos.parse(input, "", "p").unwrap().to_string().len());
            }
            assert!(repos.resolution_size_bound("//p:x", "dep+", "").is_ok());
            assert_eq!(repos.parse("//p:x", "dep+", "").unwrap().repository, "dep+");
            assert!(repos.state.resolved.get().is_none());
            assert!(repos.parse("@//p:x", "dep+", "").is_err());
            assert!(repos.parse("@dep//p:x", "", "").is_err());
            assert!(repos.state.resolved.get().is_some());
        }
    }

    #[test]
    fn local_overrides_have_strict_per_repository_aliases() {
        let f = Fixture::new();
        f.write("main/MODULE.bazel", "module(name='main')\nbazel_dep(name='dep',version='1',repo_name='alias')\nlocal_path_override(module_name='dep',path='../dep')\n");
        f.write(
            "dep/MODULE.bazel",
            "module(name='dep',repo_name='self_dep')\n",
        );
        let repos = RepositorySet::new(f.0.join("main"));
        let label = repos.parse("@alias//same:x", "", "").unwrap();
        assert_eq!(label.repository, "dep+");
        assert_eq!(
            repos.root(&label.repository).unwrap(),
            std::fs::canonicalize(f.0.join("dep")).unwrap()
        );
        assert_eq!(repos.parse("@self_dep//same:x", "dep+", "").unwrap(), label);
        assert!(
            repos
                .parse("@//same:x", "dep+", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert_eq!(
            repos.parse("@@//same:x", "dep+", "").unwrap().repository,
            ""
        );
        assert_eq!(repos.parse("//same:x", "dep+", "").unwrap(), label);
        assert!(repos.parse("@alias//same:x", "dep+", "").is_err());
        assert!(repos.parse("@dep+//same:x", "", "").is_err());
        assert_eq!(repos.parse("@@dep+//same:x", "", "").unwrap(), label);
        assert_ne!(
            repos.parse("//same:x", "", "").unwrap().package_id(),
            label.package_id()
        );
        let visibility = crate::visibility::Visibility::parse_in(
            &["@alias//same:__pkg__".into()],
            &Label::parse("//owner:x", "").unwrap().package_id(),
            &repos,
        )
        .unwrap();
        assert!(visibility.allows_in(
            &Label::parse("//owner:x", "").unwrap().package_id(),
            &label.package_id()
        ));
        assert!(!visibility.allows_in(
            &Label::parse("//owner:x", "").unwrap().package_id(),
            &Label::parse("//same:x", "").unwrap().package_id()
        ));
        assert!(
            repos
                .root("unselected+")
                .unwrap_err()
                .contains("not materialized")
        );
    }

    #[test]
    fn graph_failure_is_cached_without_fallback() {
        let f = Fixture::new();
        let repos = RepositorySet::new(f.0.clone());
        let error = repos.resolve_graph().unwrap_err();
        f.write("MODULE.bazel", "module(name='main')\n");
        assert_eq!(repos.resolve_graph().unwrap_err(), error);
        assert!(repos.root("").is_ok());
    }

    #[test]
    fn direct_repository_aliases_resolve_without_definition_io_and_are_owner_scoped() {
        let f = Fixture::new();
        let repos = f.registry();
        f.write("main/MODULE.bazel", "module(name='main')\nbazel_dep(name='dep',version='1')\nr=use_repo_rule('//:missing.bzl','r')\nr(name='root_generated')\n");
        f.write("registry/modules/dep/1/MODULE.bazel", "module(name='dep',version='1')\nr=use_repo_rule('//:missing.bzl','r')\nr(name='dep_generated')\nr(name='ignored',dev_dependency=True)\n");
        assert!(repos.root("").is_ok());
        assert!(repos.state.resolved.get().is_none());
        assert_eq!(
            repos.parse("@dep//:file", "", "").unwrap().repository,
            "dep+"
        );
        for (name, owner, canonical) in [
            ("root_generated", "", "+r+root_generated"),
            ("dep_generated", "dep+", "dep++r+dep_generated"),
        ] {
            let label = repos.parse(&format!("@{name}//:file"), owner, "").unwrap();
            assert_eq!(label.repository, canonical);
            assert_eq!(repos.mapping(owner).unwrap()[name], canonical);
            assert_eq!(
                repos
                    .parse(&format!("@{name}//:file"), canonical, "")
                    .unwrap(),
                label
            );
            assert!(
                repos
                    .parse("@unknown//:file", canonical, "")
                    .unwrap_err()
                    .contains("unknown apparent repository")
            );
        }
        for (name, owner) in [
            ("dep_generated", ""),
            ("root_generated", "dep+"),
            ("ignored", "dep+"),
        ] {
            assert!(
                repos
                    .parse(&format!("@{name}//:file"), owner, "")
                    .unwrap_err()
                    .contains("unknown apparent repository")
            );
        }
        assert!(repos.state.registry_roots.get().is_none());
        assert!(!f.0.join("main/bazel-rs-out").exists());
    }

    #[test]
    fn direct_definition_failure_is_demanded_and_cached_only_in_this_runtime() {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            "module(name='main')\nr=use_repo_rule('//:missing.bzl','r')\nr(name='generated')\n",
        );
        f.write("BUILD", "");
        let repos = RepositorySet::new(f.0.clone());
        let canonical = repos.parse("@generated//:file", "", "").unwrap().repository;
        assert_eq!(canonical, "+r+generated");
        assert!(!f.0.join("bazel-rs-out").exists());
        let error = repos.root(&canonical).unwrap_err();
        assert!(error.contains("missing.bzl"), "{error}");
        f.write("missing.bzl", "r = 1\n");
        assert_eq!(repos.clone().root(&canonical).unwrap_err(), error);
        let fresh = repos.with_source_cache("another-cache".into());
        assert!(
            fresh
                .root(&canonical)
                .unwrap_err()
                .contains("expected a frozen repository_rule")
        );
        assert!(!f.0.join("another-cache").exists());
    }

    #[test]
    fn ordinary_import_aliases_are_metadata_only_and_owner_scoped() {
        let f = Fixture::new();
        let repos = f.registry();
        f.write("main/MODULE.bazel", "module(name='main')\nbazel_dep(name='dep',version='1')\ne=use_extension('@dep//:absent.bzl','extension')\nuse_repo(e, local='generated')\nr=use_repo_rule('//:also_absent.bzl','r')\nr(name='direct')\n");
        f.write("registry/modules/dep/1/MODULE.bazel", "module(name='dep',version='1')\ne=use_extension('//:absent.bzl','extension')\nuse_repo(e, own='generated')\n");
        let label = repos.parse("@local//:file", "", "").unwrap();
        assert_eq!(label.repository, "dep++extension+generated");
        assert_eq!(repos.parse("@own//:file", "dep+", "").unwrap(), label);
        assert_eq!(repos.mapping("").unwrap()["local"], label.repository);
        assert_eq!(
            repos.mapping("+r+direct").unwrap()["local"],
            label.repository
        );
        assert!(
            repos
                .parse("@local//:file", "dep+", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert!(
            repos
                .parse("@own//:file", "", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert!(repos.state.registry_roots.get().is_none());
        assert!(!f.0.join("main/bazel-rs-out").exists());
    }

    #[test]
    fn ordinary_definition_failure_is_demanded_and_shared_by_root_and_mapping() {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            "e=use_extension('//:absent.bzl','extension')\nuse_repo(e,'generated')\n",
        );
        f.write("BUILD", "");
        let repos = RepositorySet::new(f.0.clone());
        let canonical = repos.parse("@generated//:file", "", "").unwrap().repository;
        assert_eq!(canonical, "+extension+generated");
        assert!(!f.0.join("bazel-rs-out").exists());
        let error = repos.root(&canonical).unwrap_err();
        assert!(error.contains("absent.bzl"), "{error}");
        f.write("absent.bzl", "extension = 1\n");
        assert_eq!(repos.mapping(&canonical).unwrap_err(), error);
        assert_eq!(repos.clone().root(&canonical).unwrap_err(), error);
        let fresh = repos.with_source_cache("fresh-cache".into());
        assert!(
            fresh
                .root(&canonical)
                .unwrap_err()
                .contains("expected a frozen module_extension")
        );
        assert!(!f.0.join("fresh-cache").exists());
    }

    #[test]
    fn unknown_ordinary_prefix_never_loads_or_executes_a_similar_extension() {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            "e=use_extension('//:extension.bzl','extension')\nuse_repo(e,'generated')\n",
        );
        f.write("BUILD", "");
        f.write("extension.bzl", "def implementation(ctx):\n    fail('callback must not run')\nextension = module_extension(implementation=implementation)\n");
        let repos = RepositorySet::new(f.0.clone());
        for canonical in [
            "+extension2+generated",
            "+extension+generated+suffix",
            "+extension+",
            "+other+generated",
        ] {
            assert!(repos.root(canonical).is_err());
            assert!(repos.mapping(canonical).is_err());
        }
        // Replacing the definition after unknown demands demonstrates that no
        // preparation result was cached for the real exact-prefix route.
        f.write("extension.bzl", "extension = 1\n");
        let error = repos.root("+extension+generated").unwrap_err();
        assert!(
            error.contains("expected a frozen module_extension"),
            "{error}"
        );
        assert!(!f.0.join("bazel-rs-out").exists());
    }

    #[test]
    fn base_aliases_stay_lazy_and_isolated_imports_fail_only_on_demand() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='main')\ne=use_extension('//:absent.bzl','extension',isolate=True)\nuse_repo(e,'generated')\n");
        let repos = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                isolated_extension_usages: true,
                ..Default::default()
            },
        );
        assert!(repos.resolution_size_bound("@main//:file", "", "").is_ok());
        assert_eq!(repos.parse("@main//:file", "", "").unwrap().repository, "");
        assert!(repos.state.direct.get().is_none());
        assert!(
            repos
                .resolution_size_bound("@unrelated//:file", "", "")
                .is_ok()
        );
        assert!(
            repos
                .parse("@unrelated//:file", "", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert!(repos.state.direct.get().is_none());
        assert!(
            repos
                .resolution_size_bound("@generated//:file", "", "")
                .unwrap_err()
                .contains("isolated module extensions unsupported")
        );
        assert!(
            repos
                .parse("@generated//:file", "", "")
                .unwrap_err()
                .contains("isolated module extensions unsupported")
        );
        assert!(repos.state.direct.get().is_none());
        let ignored = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                ignore_dev_dependencies: true,
                isolated_extension_usages: true,
                ..Default::default()
            },
        );
        f.write("MODULE.bazel", "e=use_extension('//:absent.bzl','extension',isolate=True,dev_dependency=True)\nuse_repo(e,'generated')\n");
        assert!(
            ignored
                .parse("@generated//:file", "", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert!(ignored.state.direct.get().is_none());
    }

    #[test]
    fn unused_invalid_definition_label_stays_lazy_until_root_demand() {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            "r=use_repo_rule('//bad/../:defs.bzl','maker')\nr(name='unused')\n",
        );
        let repos = RepositorySet::new(f.0.clone());
        let canonical = repos.parse("@unused//:file", "", "").unwrap().repository;
        assert_eq!(canonical, "+maker+unused");
        assert!(!f.0.join("bazel-rs-out").exists());
        assert!(repos.root(&canonical).is_err());
    }

    #[test]
    fn ignored_root_direct_repositories_do_not_enter_namespace() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "module(name='main')\nr=use_repo_rule('//:missing.bzl','r')\nr(name='ignored',dev_dependency=True)\n");
        let repos = RepositorySet::with_options(
            f.0.clone(),
            ResolverOptions {
                ignore_dev_dependencies: true,
                ..Default::default()
            },
        );
        assert!(
            repos
                .parse("@ignored//:file", "", "")
                .unwrap_err()
                .contains("unknown apparent repository")
        );
        assert!(
            repos
                .resolve_graph()
                .unwrap()
                .root
                .extension_usages
                .is_empty()
        );
    }

    #[test]
    fn registry_metadata_is_never_a_repository_root() {
        let f = Fixture::new();
        f.write(
            "main/MODULE.bazel",
            "module(name='main')\nbazel_dep(name='dep',version='1')\n",
        );
        f.write(
            "registry/modules/dep/1/MODULE.bazel",
            "module(name='dep',version='1')\n",
        );
        let repos = RepositorySet::with_options(
            f.0.join("main"),
            ResolverOptions {
                registries: vec![f.0.join("registry").into()],
                ..ResolverOptions::default()
            },
        );
        let label = repos.parse("@dep//p:x", "", "").unwrap();
        assert!(
            repos
                .root(&label.repository)
                .unwrap_err()
                .contains("not materialized")
        );
    }

    #[test]
    fn registry_absolute_local_path_is_live_and_registry_module_is_authoritative() {
        let f = Fixture::new();
        let repos = f.registry();
        // Outside the main workspace, and no valid source MODULE is required.
        f.write(
            "live/MODULE.bazel",
            "this source MODULE must never be evaluated !!!",
        );
        f.write("live/BUILD", "exports_files(['data'])");
        f.write("live/data", "before");
        f.source(serde_json::json!({"type":"local_path", "path": f.0.join("live")}));
        let root = repos.root("dep+").unwrap();
        assert_eq!(root, std::fs::canonicalize(f.0.join("live")).unwrap());
        assert_eq!(repos.resolve_graph().unwrap().modules["dep+"].name, "dep");
        assert_eq!(repos.resolve_graph().unwrap().modules["dep+"].version, "1");
        f.write("live/data", "after");
        assert_eq!(std::fs::read_to_string(root.join("data")).unwrap(), "after");
        // Both success and failure are cached, without reevaluating descriptors.
        f.source(serde_json::json!({"type":"archive"}));
        assert_eq!(repos.root("dep+").unwrap(), root);
    }

    #[test]
    fn local_path_sources_reject_override_transformations_without_mutating_live_tree() {
        for options in [
            "patches=[':fix.patch'],patch_strip=1",
            "patch_cmds=['touch command-ran']",
            "patches=['@@external+//:missing.patch']",
        ] {
            let f = Fixture::new();
            let repos = f.registry();
            f.write("main/MODULE.bazel", &format!("bazel_dep(name='dep',version='1')\nsingle_version_override(module_name='dep',{options})\n"));
            f.write("main/BUILD", "");
            f.write(
                "main/fix.patch",
                "--- a/data\n+++ b/data\n@@ -1 +1 @@\n-before\n+after\n",
            );
            f.write("live/data", "before\n");
            f.write("live/MODULE.bazel", "invalid live MODULE !!!");
            f.source(serde_json::json!({"type":"local_path", "path":f.0.join("live")}));
            assert_eq!(repos.resolve_graph().unwrap().modules.len(), 1);
            assert!(repos.state.registry_roots.get().is_none());
            let error = repos.root("dep+").unwrap_err();
            assert!(
                error.contains("unsupported for local_path source"),
                "{error}"
            );
            assert_eq!(std::fs::read(f.0.join("live/data")).unwrap(), b"before\n");
            assert_eq!(
                std::fs::read(f.0.join("live/MODULE.bazel")).unwrap(),
                b"invalid live MODULE !!!"
            );
            assert!(!f.0.join("main/command-ran").exists());
            assert!(!f.0.join("main/bazel-rs-out").exists());
        }
    }

    #[test]
    fn strip_only_override_keeps_local_path_sources_live() {
        let f = Fixture::new();
        let repos = f.registry();
        f.write("main/MODULE.bazel", "bazel_dep(name='dep',version='1')\nsingle_version_override(module_name='dep',patch_strip=3)\n");
        f.write("live/data", "before");
        f.source(serde_json::json!({"type":"local_path", "path":f.0.join("live")}));
        let root = repos.root("dep+").unwrap();
        f.write("live/data", "after");
        assert_eq!(std::fs::read(root.join("data")).unwrap(), b"after");
        assert!(!f.0.join("main/bazel-rs-out").exists());
    }

    #[test]
    fn archive_commands_and_external_patches_fail_before_fetch_or_cache_creation() {
        for (options, diagnostic) in [
            ("patch_cmds=['touch command-ran']", "patch_cmds"),
            (
                "patches=['@@external+//missing:fix.patch']",
                "canonical external patch",
            ),
        ] {
            let f = Fixture::new();
            let repos = f.registry();
            f.write("main/MODULE.bazel", &format!("bazel_dep(name='dep',version='1')\nsingle_version_override(module_name='dep',{options})\n"));
            // Deliberately invalid descriptor: unsupported local operations must
            // be diagnosed before archive parsing, fetching or cache creation.
            f.source(serde_json::json!({"type":"archive"}));
            assert_eq!(repos.resolve_graph().unwrap().modules.len(), 1);
            let error = repos.root("dep+").unwrap_err();
            assert!(error.contains(diagnostic), "{error}");
            assert!(!f.0.join("main/command-ran").exists());
            assert!(!f.0.join("main/bazel-rs-out").exists());
        }
    }

    #[test]
    fn registry_relative_paths_use_absolute_or_registry_relative_base() {
        for absolute in [false, true] {
            let f = Fixture::new();
            let repos = f.registry();
            f.write("sources/dep/BUILD", "");
            f.source(serde_json::json!({"type":"local_path", "path":"dep"}));
            let base = if absolute {
                f.0.join("sources")
            } else {
                PathBuf::from("../sources")
            };
            f.write(
                "registry/bazel_registry.json",
                &serde_json::json!({
                    "module_base_path": base, "mirrors": ["https://unused.invalid/"]
                })
                .to_string(),
            );
            assert_eq!(
                repos.root("dep+").unwrap(),
                std::fs::canonicalize(f.0.join("sources/dep")).unwrap()
            );
        }
    }

    #[test]
    fn unused_registry_sources_remain_unmaterialized() {
        let f = Fixture::new();
        let repos = f.registry();
        f.write("main/MODULE.bazel", "module(name='main')\nbazel_dep(name='dep',version='1')\nbazel_dep(name='local',version='1')\nlocal_path_override(module_name='local',path='../local')\n");
        f.write("local/MODULE.bazel", "module(name='local')\n");
        // Invalid before any download is attempted, even with archive support.
        f.source(serde_json::json!({"type":"archive", "url":17}));
        assert!(repos.root("").is_ok());
        assert!(repos.state.resolved.get().is_none());
        assert!(repos.root("local+").is_ok());
        assert!(repos.state.registry_roots.get().is_none());
        assert!(repos.root("dep+").unwrap_err().contains("url"));
    }

    #[test]
    fn source_descriptors_reject_unsupported_or_malformed_values() {
        for descriptor in [
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"type":null}),
            serde_json::json!({"type":"archive"}),
            serde_json::json!({"type":"git"}),
            serde_json::json!({"type":"unknown"}),
            serde_json::json!({"type":"local_path"}),
            serde_json::json!({"type":"local_path","path":null}),
            serde_json::json!({"type":"local_path","path":7}),
            serde_json::json!({"type":"local_path","path":""}),
            serde_json::json!({"type":"local_path","path":"bad\u{0000}path"}),
            serde_json::json!({"type":"local_path","path":".","patches":{}}),
            serde_json::json!({"type":"local_path","path":".","unknown":true}),
        ] {
            let f = Fixture::new();
            let repos = f.registry();
            f.source(descriptor.clone());
            assert!(repos.root("dep+").is_err(), "accepted {descriptor}");
        }
        let f = Fixture::new();
        let repos = f.registry();
        f.write("registry/modules/dep/1/source.json", "{invalid JSON");
        assert!(
            repos
                .root("dep+")
                .unwrap_err()
                .contains("invalid registry JSON")
        );
    }

    #[test]
    fn relative_source_requires_valid_registry_base_configuration() {
        for config in [
            None,
            Some("null"),
            Some("[]"),
            Some("{"),
            Some("{}"),
            Some("{\"module_base_path\":null}"),
            Some("{\"module_base_path\":5}"),
            Some("{\"module_base_path\":\"bad\\u0000path\"}"),
        ] {
            let f = Fixture::new();
            let repos = f.registry();
            f.source(serde_json::json!({"type":"local_path","path":"dep"}));
            if let Some(config) = config {
                f.write("registry/bazel_registry.json", config);
            }
            assert!(repos.root("dep+").is_err(), "accepted {config:?}");
        }
    }

    #[test]
    fn local_source_requires_existing_directory_and_caches_errors() {
        for target in ["missing", "file"] {
            let f = Fixture::new();
            let repos = f.registry();
            f.write("file", "not a directory");
            f.source(serde_json::json!({"type":"local_path", "path":f.0.join(target)}));
            let error = repos.root("dep+").unwrap_err();
            f.source(serde_json::json!({"type":"local_path", "path":f.0}));
            assert_eq!(repos.root("dep+").unwrap_err(), error);
        }
    }

    #[test]
    fn selected_registry_source_does_not_fall_back_to_another_registry() {
        let f = Fixture::new();
        let _ = f.registry();
        f.write(
            "other/modules/dep/1/MODULE.bazel",
            "module(name='dep',version='1')\n",
        );
        f.write(
            "other/modules/dep/1/source.json",
            &serde_json::json!({"type":"local_path","path":f.0}).to_string(),
        );
        let repos = RepositorySet::with_options(
            f.0.join("main"),
            ResolverOptions {
                registries: vec![f.0.join("registry").into(), f.0.join("other").into()],
                ..ResolverOptions::default()
            },
        );
        let error = repos.root("dep+").unwrap_err();
        assert!(
            error.contains("registry/modules/dep/1/source.json"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn registry_metadata_symlinks_are_rejected_but_declared_source_symlink_is_allowed() {
        use std::os::unix::fs::symlink;
        for config in [false, true] {
            let f = Fixture::new();
            let repos = f.registry();
            f.write("elsewhere.json", "{}");
            let path = if config {
                f.source(serde_json::json!({"type":"local_path","path":"dep"}));
                "registry/bazel_registry.json"
            } else {
                "registry/modules/dep/1/source.json"
            };
            symlink(f.0.join("elsewhere.json"), f.0.join(path)).unwrap();
            assert!(
                repos
                    .root("dep+")
                    .unwrap_err()
                    .contains("symlink registry paths")
            );
        }
        let f = Fixture::new();
        let repos = f.registry();
        f.write("live/BUILD", "");
        symlink(f.0.join("live"), f.0.join("live-link")).unwrap();
        f.source(serde_json::json!({"type":"local_path","path":f.0.join("live-link")}));
        assert_eq!(
            repos.root("dep+").unwrap(),
            std::fs::canonicalize(f.0.join("live")).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn source_descriptor_checks_ancestor_components_after_graph_resolution() {
        let f = Fixture::new();
        let repos = f.registry();
        repos.resolve_graph().unwrap();
        std::fs::rename(f.0.join("registry/modules/dep/1"), f.0.join("relocated")).unwrap();
        std::os::unix::fs::symlink(f.0.join("relocated"), f.0.join("registry/modules/dep/1"))
            .unwrap();
        assert!(
            repos
                .root("dep+")
                .unwrap_err()
                .contains("symlink registry paths")
        );
    }

    #[test]
    fn link_blocked_prefixes_cover_the_store_and_the_cli_cache_root() {
        let temp = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let cli =
            RepositorySet::new(root.clone()).with_source_cache(root.join("cache/repositories"));
        assert_eq!(
            cli.link_blocked_prefixes(),
            [root.join("cache/repositories"), root.join("cache")]
        );
        let other = RepositorySet::new(root.clone()).with_source_cache(root.join("store"));
        assert_eq!(other.link_blocked_prefixes(), [root.join("store")]);
    }

    /// The no-demand guard on a module repository's materialization slot
    /// (review §1.2): a materialized root is served under the guard; an
    /// unfetched one fails with the sentinel instead of fetching, and a
    /// later unguarded demand materializes it.
    #[test]
    fn guarded_root_slot_honors_the_no_demand_guard() {
        use std::sync::OnceLock;
        let materialized = OnceLock::new();
        materialized.set(Ok(PathBuf::from("/ready"))).unwrap();
        assert_eq!(
            guarded_root_slot(&materialized, "ready", || Ok(PathBuf::from("/never"))),
            Ok(Path::new("/ready"))
        );
        {
            let _guard = crate::repository_demand::no_demand();
            let error = guarded_root_slot(&OnceLock::new(), "fresh", || Ok(PathBuf::from("/x")))
                .unwrap_err();
            assert!(
                crate::repository_demand::is_needs_repository(&error),
                "{error}"
            );
            // A ready value still serves under the guard.
            assert_eq!(
                guarded_root_slot(&materialized, "ready", || Ok(PathBuf::from("/never"))),
                Ok(Path::new("/ready"))
            );
        }
        assert_eq!(
            guarded_root_slot(&OnceLock::new(), "fresh", || Ok(PathBuf::from("/x"))).unwrap(),
            Path::new("/x")
        );
    }

    /// Pinned mode (crate::snapshot::replay, PLAN-L2 update 1 §(a)): roots,
    /// mappings, label parsing, link policy and definition loads answer from
    /// the tables; MODULE.bazel is never read, the graph never resolved,
    /// the catalog never built; anything unpinned is an error.
    #[test]
    fn pinned_sets_answer_from_tables_never_resolve_and_refuse_unpinned_repositories() {
        use crate::snapshot::replay::{PinnedMapping, PinnedRoot, PinnedTables};
        let f = Fixture::new();
        // Evaluating this MODULE.bazel would fail: a pinned set never reads it.
        f.write(
            "main/MODULE.bazel",
            "fail('a pinned set reads no MODULE.bazel')\n",
        );
        f.write("main/BUILD", "");
        f.write("dep/BUILD", "");
        f.write(
            "dep/defs.bzl",
            "load('@dep//:more.bzl', 'VALUE')\ndef _impl(ctx):\n    ctx.file('value', VALUE)\nR = repository_rule(implementation = _impl, local = True)\n",
        );
        f.write("dep/more.bzl", "VALUE = 'from dep'\n");
        let mapping = |entries: &[(&str, &str)]| PinnedMapping {
            mapping: entries
                .iter()
                .map(|(apparent, canonical)| ((*apparent).to_owned(), (*canonical).to_owned()))
                .collect(),
            isolated: BTreeSet::new(),
        };
        let tables = PinnedTables {
            main_root: f.0.join("main"),
            source_cache: f.0.join("cache"),
            roots: BTreeMap::from([(
                "dep+".to_owned(),
                PinnedRoot {
                    path: f.0.join("dep"),
                    generated: false,
                },
            )]),
            mappings: BTreeMap::from([
                (String::new(), mapping(&[("dep", "dep+")])),
                ("dep+".to_owned(), mapping(&[("dep", "dep+")])),
            ]),
        };
        let set = Arc::new(RepositorySet::pinned(
            tables,
            ResolverOptions::default(),
            crate::repository_environment::Snapshot::default(),
            true,
        ));
        assert_eq!(set.root("").unwrap(), f.0.join("main"));
        assert_eq!(set.root("dep+").unwrap(), f.0.join("dep"));
        assert_eq!(
            set.parse("@dep//:defs.bzl", "", "").unwrap().repository,
            "dep+"
        );
        assert_eq!(set.parse("//:x", "dep+", "").unwrap().repository, "dep+");
        assert!(
            set.parse("@absent//:x", "", "")
                .unwrap_err()
                .starts_with("unknown apparent repository")
        );
        for error in [
            set.root("other+").unwrap_err(),
            set.mapping("other+").unwrap_err(),
            set.parse("@dep//:x", "other+", "").unwrap_err(),
            set.resolve_graph().map(|_| ()).unwrap_err(),
            set.validate_root_module().unwrap_err(),
        ] {
            assert!(error.contains("not pinned"), "{error}");
        }
        assert!(!set.is_repository_rule_generated("dep+"));
        assert_eq!(
            set.materialized_roots(),
            vec![
                (String::new(), f.0.join("main")),
                ("dep+".to_owned(), f.0.join("dep"))
            ]
        );
        // A definition loads through pinned roots and mappings only.
        let loaded = loading::load_module_extension_in(
            set.clone(),
            &Label::parse_canonical("@@dep+//:defs.bzl").unwrap(),
            "R",
            &crate::package::module_bzl_globals(),
        )
        .unwrap();
        assert!(repository_rule::unpack(&loaded.value).unwrap().local);
        assert_eq!(loaded.sources.len(), 2);
        assert!(set.state.root_module.get().is_none());
        assert!(set.state.resolved.get().is_none());
        assert!(set.state.direct.get().is_none());
        assert!(set.state.registry_roots.get().is_none());
        assert!(!f.0.join("cache").exists());
    }
}
